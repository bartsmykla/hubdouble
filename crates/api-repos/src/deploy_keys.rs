use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::StatusCode;
use http::header::LOCATION;
use hubdouble_admin::{Admin, Registrar, SeedCtx};
use hubdouble_model::{AccountKind, ApiError, FieldError, Grant, Requirement, Scope, Timestamp};
use hubdouble_render::Urls;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Deleted, Entity, Repos, Rows, Tx, TxMut};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::invitations::{administers, paged, seeded_person, seeded_repository, sender};

const READ: Requirement = Requirement {
    any_of: &[Grant::read("administration")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};
const WRITE: Requirement = Requirement {
    any_of: &[Grant::write("administration")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

const MIN_RSA_BITS: usize = 3072;
const KEY_TYPES: [&str; 7] = [
    "ssh-ed25519",
    "ssh-rsa",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

pub(crate) type DeployKeys = Rows<DeployKey>;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DeployKey {
    pub(crate) id: i64,
    pub(crate) repo_id: i64,
    pub(crate) key: String,
    pub(crate) title: String,
    pub(crate) read_only: bool,
    pub(crate) added_by_id: Option<i64>,
    pub(crate) created_at: Timestamp,
    pub(crate) last_used: Option<Timestamp>,
}

impl Entity for DeployKey {
    fn id(&self) -> i64 {
        self.id
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![self.key.clone()]
    }
}

pub(crate) fn register(r: &mut Registrar<'_>) {
    r.store.register_table::<DeployKeys>().on_delete(forget);
    let rest = &mut *r.rest;
    rest.handle("repos/list-deploy-keys", READ, list);
    rest.handle("repos/create-deploy-key", WRITE, create);
    rest.handle("repos/get-deploy-key", READ, get);
    rest.handle("repos/delete-deploy-key", WRITE, delete);
    seed(r.admin);
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    if let Deleted::Repo(repo) = deleted {
        tx.table_mut::<DeployKeys>().remove_in_repo(repo.id);
    }
    Ok(())
}

#[derive(Serialize)]
struct View<'a> {
    id: i64,
    key: &'a str,
    url: String,
    title: &'a str,
    verified: bool,
    created_at: Timestamp,
    read_only: bool,
    added_by: Option<&'a str>,
    last_used: Option<Timestamp>,
    enabled: bool,
}

fn view<'a>(tx: &'a Tx, urls: &Urls, full_name: &str, key: &'a DeployKey) -> View<'a> {
    let accounts = tx.table::<Accounts>();
    View {
        id: key.id,
        key: &key.key,
        url: format!("{}/repos/{full_name}/keys/{}", urls.api, key.id),
        title: &key.title,
        verified: true,
        created_at: key.created_at,
        read_only: key.read_only,
        added_by: key.added_by_id.map(|id| accounts.author(id).login.as_str()),
        last_used: key.last_used,
        enabled: true,
    }
}

fn invalid_key(message: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "PublicKey".to_owned(),
        field: "key".to_owned(),
        code: "custom".to_owned(),
        message: Some(message.to_owned()),
        value: None,
    })
}

fn wire_strings(mut bytes: &[u8]) -> Option<Vec<&[u8]>> {
    let mut fields = Vec::with_capacity(4);
    while !bytes.is_empty() {
        let length = usize::try_from(u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?)).ok()?;
        let end = 4usize.checked_add(length)?;
        fields.push(bytes.get(4..end)?);
        bytes = &bytes[end..];
    }
    Some(fields)
}

fn positive(mpint: &[u8]) -> bool {
    mpint.first().is_some_and(|b| b & 0x80 == 0) && mpint.iter().any(|b| *b != 0)
}

fn rsa_exponent(mpint: &[u8]) -> bool {
    let digits: Vec<u8> = mpint.iter().copied().skip_while(|b| *b == 0).collect();
    positive(mpint)
        && digits.last().is_some_and(|b| b & 1 == 1)
        && (digits.len() > 1 || digits.first().is_some_and(|b| *b >= 3))
}

fn ecdsa_point(curve: &[u8], point: &[u8]) -> bool {
    let size = match curve {
        b"nistp256" => 32,
        b"nistp384" => 48,
        b"nistp521" => 66,
        _ => return false,
    };
    point.len() == 1 + 2 * size && point[0] == 4
}

fn well_formed(kind: &str, fields: &[&[u8]]) -> bool {
    match (kind, fields) {
        ("ssh-ed25519", [_, key]) => key.len() == 32,
        ("ssh-rsa", [_, exponent, modulus]) => rsa_exponent(exponent) && positive(modulus),
        ("sk-ssh-ed25519@openssh.com", [_, key, application]) => {
            key.len() == 32 && !application.is_empty()
        }
        ("sk-ecdsa-sha2-nistp256@openssh.com", [_, curve, point, application]) => {
            *curve == b"nistp256" && ecdsa_point(curve, point) && !application.is_empty()
        }
        (ecdsa, [_, curve, point]) => {
            ecdsa
                .strip_prefix("ecdsa-sha2-")
                .is_some_and(|named| named.as_bytes() == *curve)
                && ecdsa_point(curve, point)
        }
        _ => false,
    }
}

fn parse_key(text: &str) -> Option<(String, Option<String>)> {
    let mut parts = text.split_ascii_whitespace();
    let kind = parts.next()?;
    let blob = parts.next()?;
    if !KEY_TYPES.contains(&kind) {
        return None;
    }
    let bytes = STANDARD.decode(blob).ok()?;
    let fields = wire_strings(&bytes)?;
    if fields.first() != Some(&kind.as_bytes()) || !well_formed(kind, &fields) {
        return None;
    }
    let comment: Vec<&str> = parts.collect();
    let comment = (!comment.is_empty()).then(|| comment.join(" "));
    Some((format!("{kind} {blob}"), comment))
}

fn short_rsa(key: &str) -> bool {
    let Some(blob) = key.strip_prefix("ssh-rsa ") else {
        return false;
    };
    let bytes = STANDARD.decode(blob).unwrap_or_default();
    let Some(fields) = wire_strings(&bytes) else {
        return true;
    };
    let modulus: Vec<u8> = fields
        .get(2)
        .map_or_default(|m| m.iter().copied().skip_while(|b| *b == 0).collect());
    let bits = modulus.first().map_or(0, |top| {
        (modulus.len() - 1) * 8 + (8 - usize::try_from(top.leading_zeros()).unwrap_or(8))
    });
    bits < MIN_RSA_BITS
}

struct NewKey {
    repo_id: i64,
    text: String,
    title: Option<String>,
    read_only: bool,
    added_by_id: Option<i64>,
    created_at: Timestamp,
    last_used: Option<Timestamp>,
}

fn insert(tx: &mut TxMut<'_>, new: NewKey, sender_id: i64) -> Result<Arc<DeployKey>, ApiError> {
    let (key, comment) = parse_key(&new.text).ok_or_else(|| {
        invalid_key("key is invalid. You must supply a key in OpenSSH public key format")
    })?;
    if short_rsa(&key) {
        return Err(invalid_key(
            "key is too short. GitHub recommends using ssh-keygen to generate a RSA key of at least 3072 bits.",
        ));
    }
    if tx.table::<DeployKeys>().by_key(&key).is_some() {
        return Err(invalid_key("key is already in use"));
    }
    let row = DeployKey {
        id: tx.next_id(),
        repo_id: new.repo_id,
        key,
        title: new.title.or(comment).unwrap_or_default(),
        read_only: new.read_only,
        added_by_id: new.added_by_id,
        created_at: new.created_at,
        last_used: new.last_used,
    };
    let row = tx.table_mut::<DeployKeys>().insert(row)?;
    send(tx, &row, "created", sender_id)?;
    Ok(row)
}

fn send(
    tx: &mut TxMut<'_>,
    key: &DeployKey,
    action: &'static str,
    sender_id: i64,
) -> Result<(), ApiError> {
    let full_name = full_name_of(tx, key.repo_id)?;
    let urls = Urls::new(tx.config(), "");
    let mut rendered = json!(view(tx, &urls, &full_name, key));
    if let Some(fields) = rendered.as_object_mut() {
        for rest_only in ["added_by", "enabled", "last_used"] {
            fields.remove(rest_only);
        }
    }
    let mut payload = Map::new();
    payload.insert("key".to_owned(), rendered);
    crate::emit(tx, "deploy_key", action, key.repo_id, sender_id, payload);
    Ok(())
}

fn full_name_of(tx: &Tx, repo_id: i64) -> Result<String, ApiError> {
    let repo = tx
        .table::<Repos>()
        .get(repo_id)
        .ok_or_else(ApiError::not_found)?;
    crate::full_name(tx, repo)
}

fn visible(ctx: &Ctx<'_>) -> Result<(), ApiError> {
    if administers(ctx.tx(), ctx.actor(), ctx.repo()?) {
        Ok(())
    } else {
        Err(ApiError::not_found())
    }
}

fn held(ctx: &Ctx<'_>) -> Result<Arc<DeployKey>, ApiError> {
    let id = ctx.param_i64("key_id")?;
    let repo_id = ctx.repo()?.id;
    ctx.tx()
        .table::<DeployKeys>()
        .get(id)
        .filter(|k| k.repo_id == repo_id)
        .cloned()
        .ok_or_else(ApiError::not_found)
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    visible(ctx)?;
    let repo = ctx.repo()?;
    let full_name = crate::full_name(ctx.tx(), repo)?;
    let rows: Vec<&Arc<DeployKey>> = ctx.tx().table::<DeployKeys>().in_repo(repo.id).collect();
    paged(ctx, &rows, |k| {
        Ok(view(ctx.tx(), ctx.urls(), &full_name, k))
    })
}

fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    visible(ctx)?;
    let key = held(ctx)?;
    let full_name = crate::full_name(ctx.tx(), ctx.repo()?)?;
    Reply::json(&view(ctx.tx(), ctx.urls(), &full_name, &key))
}

#[derive(Deserialize)]
struct Create {
    key: Option<String>,
    title: Option<String>,
    read_only: Option<bool>,
}

fn create(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let body: Create = ctx.body()?;
    let text = body
        .key
        .ok_or_else(|| ApiError::unprocessable("Invalid request.\n\n\"key\" wasn't supplied."))?;
    let repo_id = ctx.repo()?.id;
    let by = sender(ctx)?;
    let added_by_id = matches!(ctx.actor(), hubdouble_auth::Actor::User { .. }).then_some(by.id);
    let new = NewKey {
        repo_id,
        text,
        title: body.title,
        read_only: body.read_only.unwrap_or(true),
        added_by_id,
        created_at: ctx.now(),
        last_used: None,
    };
    let key = insert(ctx.tx_mut()?, new, by.id)?;
    let full_name = crate::full_name(ctx.tx(), ctx.repo()?)?;
    let rendered = view(ctx.tx(), ctx.urls(), &full_name, &key);
    let location = rendered.url.clone();
    Reply::json(&rendered)?
        .status(StatusCode::CREATED)
        .header(LOCATION, &location)
}

fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let key = held(ctx)?;
    let by = sender(ctx)?;
    let tx = ctx.tx_mut()?;
    tx.table_mut::<DeployKeys>().remove(key.id);
    send(tx, &key, "deleted", by.id)?;
    Ok(Reply::empty())
}

fn seed(admin: &mut Admin) {
    admin.kind("deploy_key", seed_key);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeySeed {
    repository: String,
    key: String,
    title: Option<String>,
    read_only: Option<bool>,
    added_by: Option<String>,
    created_at: Option<String>,
    last_used: Option<String>,
}

fn time(text: Option<&str>, field: &str) -> Result<Option<Timestamp>, ApiError> {
    text.map(|t| {
        Timestamp::parse(t)
            .map_err(|_| ApiError::unprocessable(format!("{field} is not an RFC 3339 time")))
    })
    .transpose()
}

fn seed_key(ctx: &mut SeedCtx<'_>, body: Value) -> Result<(), ApiError> {
    let seed: KeySeed =
        serde_json::from_value(body).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    let repo = seeded_repository(&ctx.tx, &seed.repository)?;
    let adder = if let Some(login) = seed.added_by.as_deref() {
        seeded_person(&ctx.tx, login)?
    } else {
        let owner = crate::owner(&ctx.tx, &repo)?;
        if owner.kind == AccountKind::Organization {
            return Err(ApiError::unprocessable(
                "added_by is required for a repository of an organization",
            ));
        }
        owner.clone()
    };
    let sender_id = adder.id;
    let new = NewKey {
        repo_id: repo.id,
        text: seed.key,
        title: seed.title,
        read_only: seed.read_only.unwrap_or(true),
        added_by_id: Some(adder.id),
        created_at: time(seed.created_at.as_deref(), "created_at")?
            .unwrap_or_else(|| ctx.clock.now()),
        last_used: time(seed.last_used.as_deref(), "last_used")?,
    };
    insert(&mut ctx.tx, new, sender_id)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use super::{STANDARD, parse_key, short_rsa};

    #[test]
    fn an_rsa_key_needs_a_modulus_of_at_least_3072_bits() {
        // Given RSA keys whose modulus has 2048, 3071 and 3072 bits, and an ed25519 key
        let modulus = |bits: usize| {
            let mut m = vec![0, 0x80];
            m.extend(vec![1; bits / 8 - 1]);
            m
        };
        let mut just_short = vec![0x7f];
        just_short.extend(vec![1; 383]);
        let lines = [
            line("ssh-rsa", &[&[1, 0, 1], &modulus(2048)]),
            line("ssh-rsa", &[&[1, 0, 1], &just_short]),
            line("ssh-rsa", &[&[1, 0, 1], &modulus(3072)]),
            ED25519.to_owned(),
        ];

        // When each is checked for its size
        let short: Vec<bool> = lines.iter().map(|l| short_rsa(l)).collect();

        // Then only the two RSA keys under 3072 bits are too short
        assert_eq!(short, [true, true, false, false]);
    }

    fn line(kind: &str, fields: &[&[u8]]) -> String {
        let mut blob = Vec::new();
        for field in std::iter::once(kind.as_bytes()).chain(fields.iter().copied()) {
            let length = u32::try_from(field.len()).unwrap_or_default();
            blob.extend_from_slice(&length.to_be_bytes());
            blob.extend_from_slice(field);
        }
        format!("{kind} {}", STANDARD.encode(blob))
    }

    #[test]
    fn rsa_ecdsa_and_security_key_lines_with_their_full_fields_parse() {
        // Given an RSA key, an ECDSA P-384 key and a security key, each with every field of its
        // wire format
        let mut point = vec![4];
        point.extend([7; 96]);
        let mut point256 = vec![4];
        point256.extend([9; 64]);
        let lines = [
            line("ssh-rsa", &[&[1, 0, 1], &[0, 0xc1, 0x22, 0x33]]),
            line("ecdsa-sha2-nistp384", &[b"nistp384", &point]),
            line(
                "sk-ecdsa-sha2-nistp256@openssh.com",
                &[b"nistp256", &point256, b"ssh:"],
            ),
        ];

        // When each is parsed
        let parsed: Vec<bool> = lines.iter().map(|l| parse_key(l).is_some()).collect();

        // Then each is a key
        assert_eq!(parsed, [true, true, true]);
    }

    const ED25519: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";

    #[test]
    fn a_key_line_parses_to_its_type_and_blob_and_keeps_its_comment() {
        // Given an ed25519 public key line with a comment of two words
        let line = format!("{ED25519} deploy at example");

        // When it is parsed
        let parsed = parse_key(&line);

        // Then the stored form drops the comment, which is returned apart
        assert_eq!(
            parsed,
            Some((ED25519.to_owned(), Some("deploy at example".to_owned())))
        );
    }

    #[test]
    fn a_key_whose_blob_names_another_type_or_an_unknown_type_is_refused() {
        // Given an ed25519 blob labelled as RSA, a DSA line, a blob that ends after its type
        // name, one with a byte past its key, RSA keys whose exponent is negative, even or
        // below 3 or whose modulus is zero, a private key header and garbage
        let blob = ED25519.split_once(' ').map_or_default(|(_, b)| b);
        let bytes = STANDARD.decode(blob).unwrap_or_default();
        let mut longer = bytes.clone();
        longer.push(0);
        let modulus: &[u8] = &[0, 0xc1, 0x23];
        let lines = [
            "ssh-rsa AAAAB3NzaC1yc2EAAAABgAAAAAED".to_owned(),
            line("ssh-rsa", &[&[0x80], modulus]),
            line("ssh-rsa", &[&[1, 0, 0], modulus]),
            line("ssh-rsa", &[&[1], modulus]),
            line("ssh-rsa", &[&[1, 0, 1], &[0, 0]]),
            format!("ssh-rsa {blob}"),
            format!("ssh-dss {blob}"),
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5".to_owned(),
            format!("ssh-ed25519 {}", STANDARD.encode(&longer)),
            "-----BEGIN OPENSSH PRIVATE KEY-----".to_owned(),
            "ssh-ed25519 not-base64!".to_owned(),
            "ssh-ed25519".to_owned(),
        ];

        // When each is parsed
        let parsed: Vec<_> = lines.iter().map(|l| parse_key(l)).collect();

        // Then none is a key
        assert!(parsed.iter().all(Option::is_none), "{parsed:?}");
    }
}
