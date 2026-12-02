use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::StatusCode;
use http::header::LOCATION;
use hubdouble_admin::{Admin, Registrar, SeedCtx};
use hubdouble_model::{AccountKind, ApiError, FieldError, Grant, Requirement, Scope, Timestamp};
use hubdouble_render::Urls;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Deleted, Entity, Repos, Rows, Tokens, Tx, TxMut};
use num_bigint::BigUint;
use serde::{Deserialize, Deserializer, Serialize};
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

const DOCS: &str = "https://docs.github.com/rest/deploy-keys/deploy-keys";
const MIN_RSA_BITS: usize = 3072;
const RSA_MINIMUM_SINCE: Timestamp = Timestamp(1_791_936_000);
const MAX_BLOB: usize = 16 * 1024;
const MAX_FIELDS: usize = 4;
const P256: &str = "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff";
const B256: &str = "5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b";
const P384: &str = "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffff0000000000000000ffffffff";
const B384: &str = "b3312fa7e23ee7e4988e056be3f82d19181d9c6efe8141120314088f5013875ac656398d8a2ed19d2a85c8edd3ec2aef";
const B521: &str = "51953eb9618e1c9a1f929a21a0b68540eea2da725b99b315f3b8b489918ef109e156193951ec7e937b1652c0bd3bb1bf073573df883d2c34f1ef451fd46b503f00";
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
    pub(crate) token_id: Option<i64>,
    pub(crate) created_at: Timestamp,
    pub(crate) last_used: Option<Timestamp>,
}

fn alive(tx: &Tx, key: &DeployKey) -> bool {
    key.token_id.is_none_or(|id| {
        tx.table::<Tokens>()
            .get(id)
            .is_some_and(|token| !token.revoked)
    })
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
    match deleted {
        Deleted::Repo(repo) => tx.table_mut::<DeployKeys>().remove_in_repo(repo.id),
        Deleted::Account(account) => tx
            .table_mut::<DeployKeys>()
            .remove_where(|k| k.token_id.is_some() && k.added_by_id == Some(account.id)),
        Deleted::Team(_) | Deleted::Environment(_) => {}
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
    ApiError::unprocessable("Validation Failed")
        .with_error(FieldError {
            resource: "PublicKey".to_owned(),
            field: "key".to_owned(),
            code: "custom".to_owned(),
            message: Some(message.to_owned()),
            value: None,
        })
        .with_docs(format!("{DOCS}#create-a-deploy-key"))
}

fn wire_strings(mut bytes: &[u8]) -> Option<Vec<&[u8]>> {
    let mut fields = Vec::with_capacity(MAX_FIELDS);
    while !bytes.is_empty() {
        if fields.len() == MAX_FIELDS {
            return None;
        }
        let length = usize::try_from(u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?)).ok()?;
        let end = 4usize.checked_add(length)?;
        fields.push(bytes.get(4..end)?);
        bytes = &bytes[end..];
    }
    Some(fields)
}

fn positive(mpint: &[u8]) -> bool {
    let redundant_zero = mpint.len() > 1 && mpint[0] == 0 && mpint[1] & 0x80 == 0;
    mpint.first().is_some_and(|b| b & 0x80 == 0) && mpint.iter().any(|b| *b != 0) && !redundant_zero
}

fn on_curve(curve: &[u8], x: &[u8], y: &[u8]) -> bool {
    let hex = |text: &str| BigUint::parse_bytes(text.as_bytes(), 16);
    let (p, b) = match curve {
        b"nistp256" => (hex(P256), hex(B256)),
        b"nistp384" => (hex(P384), hex(B384)),
        b"nistp521" => (Some((BigUint::from(1u8) << 521u32) - 1u8), hex(B521)),
        _ => return false,
    };
    let (Some(p), Some(b)) = (p, b) else {
        return false;
    };
    let x = BigUint::from_bytes_be(x);
    let y = BigUint::from_bytes_be(y);
    if x >= p || y >= p {
        return false;
    }
    let three = BigUint::from(3u8);
    let right = (x.modpow(&three, &p) + &b + &p * &three - (&x * &three) % &p) % &p;
    y.modpow(&BigUint::from(2u8), &p) == right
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
    point.len() == 1 + 2 * size
        && point[0] == 4
        && on_curve(curve, &point[1..=size], &point[1 + size..])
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

#[derive(Debug, PartialEq)]
struct ParsedKey {
    key: String,
    comment: Option<String>,
    short_rsa: bool,
}

fn parse_key(text: &str) -> Option<ParsedKey> {
    if text.trim_end_matches(['\r', '\n']).contains(['\r', '\n']) {
        return None;
    }
    let mut parts = text.split_ascii_whitespace();
    let kind = parts.next()?;
    let blob = parts.next()?;
    if !KEY_TYPES.contains(&kind) || blob.len() > MAX_BLOB {
        return None;
    }
    let bytes = STANDARD.decode(blob).ok()?;
    let fields = wire_strings(&bytes)?;
    if fields.first() != Some(&kind.as_bytes()) || !well_formed(kind, &fields) {
        return None;
    }
    let short_rsa = kind == "ssh-rsa" && fields.get(2).is_some_and(|m| bits(m) < MIN_RSA_BITS);
    let comment: Vec<&str> = parts.collect();
    Some(ParsedKey {
        key: format!("{kind} {}", STANDARD.encode(&bytes)),
        comment: (!comment.is_empty()).then(|| comment.join(" ")),
        short_rsa,
    })
}

fn bits(mpint: &[u8]) -> usize {
    let digits: &[u8] = mpint
        .iter()
        .position(|b| *b != 0)
        .map_or(&[], |first| &mpint[first..]);
    digits.first().map_or(0, |top| {
        (digits.len() - 1) * 8 + (8 - usize::try_from(top.leading_zeros()).unwrap_or(8))
    })
}

struct NewKey {
    repo_id: i64,
    text: String,
    title: Option<String>,
    read_only: bool,
    added_by_id: Option<i64>,
    token_id: Option<i64>,
    created_at: Timestamp,
    last_used: Option<Timestamp>,
}

fn insert(tx: &mut TxMut<'_>, new: NewKey, sender_id: i64) -> Result<Arc<DeployKey>, ApiError> {
    let ParsedKey {
        key,
        comment,
        short_rsa,
    } = parse_key(&new.text).ok_or_else(|| {
        invalid_key("key is invalid. You must supply a key in OpenSSH public key format")
    })?;
    if short_rsa && new.created_at >= RSA_MINIMUM_SINCE {
        return Err(invalid_key(
            "key is too short. GitHub recommends using ssh-keygen to generate a RSA key of at least 3072 bits.",
        ));
    }
    if let Some(held) = tx.table::<DeployKeys>().by_key(&key).cloned() {
        if alive(tx, &held) {
            return Err(invalid_key("key is already in use"));
        }
        tx.table_mut::<DeployKeys>().remove(held.id);
    }
    let row = DeployKey {
        id: tx.next_id(),
        repo_id: new.repo_id,
        key,
        title: new.title.or(comment).unwrap_or_default(),
        read_only: new.read_only,
        added_by_id: new.added_by_id,
        token_id: new.token_id,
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

fn not_found(ctx: &Ctx<'_>) -> ApiError {
    let anchor = match ctx.operation_id() {
        "repos/list-deploy-keys" => "list-deploy-keys",
        "repos/create-deploy-key" => "create-a-deploy-key",
        "repos/delete-deploy-key" => "delete-a-deploy-key",
        _ => "get-a-deploy-key",
    };
    ApiError::not_found().with_docs(format!("{DOCS}#{anchor}"))
}

fn visible(ctx: &Ctx<'_>) -> Result<(), ApiError> {
    crate::require_org_sso(ctx.tx(), ctx.actor(), ctx.repo()?)?;
    if administers(ctx.tx(), ctx.actor(), ctx.repo()?) {
        Ok(())
    } else {
        Err(not_found(ctx))
    }
}

fn held(ctx: &Ctx<'_>) -> Result<Arc<DeployKey>, ApiError> {
    let id = ctx.param_i64("key_id").map_err(|_| not_found(ctx))?;
    let repo_id = ctx.repo()?.id;
    ctx.tx()
        .table::<DeployKeys>()
        .get(id)
        .filter(|k| k.repo_id == repo_id && alive(ctx.tx(), k))
        .cloned()
        .ok_or_else(|| not_found(ctx))
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    visible(ctx)?;
    let repo = ctx.repo()?;
    let full_name = crate::full_name(ctx.tx(), repo)?;
    let rows: Vec<&Arc<DeployKey>> = ctx
        .tx()
        .table::<DeployKeys>()
        .in_repo(repo.id)
        .filter(|k| alive(ctx.tx(), k))
        .collect();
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
    #[serde(default, deserialize_with = "present")]
    title: Option<String>,
    #[serde(default, deserialize_with = "present")]
    read_only: Option<bool>,
}

pub(crate) fn present<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

fn create(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    crate::require_org_sso(ctx.tx(), ctx.actor(), ctx.repo()?)?;
    crate::invitations::object_body(ctx)?;
    let body: Create = ctx.body()?;
    let text = body
        .key
        .ok_or_else(|| ApiError::unprocessable("Invalid request.\n\n\"key\" wasn't supplied."))?;
    let repo_id = ctx.repo()?.id;
    let by = sender(ctx)?;
    let added_by_id = matches!(ctx.actor(), hubdouble_auth::Actor::User { .. }).then_some(by.id);
    let token_id = match ctx.actor() {
        hubdouble_auth::Actor::User { token, .. } if token.app_id.is_none() => Some(token.id),
        _ => None,
    };
    let new = NewKey {
        repo_id,
        text,
        title: body.title,
        read_only: body.read_only.unwrap_or(false),
        added_by_id,
        token_id,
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
    crate::require_org_sso(ctx.tx(), ctx.actor(), ctx.repo()?)?;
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
        read_only: seed.read_only.unwrap_or(false),
        added_by_id: Some(adder.id),
        token_id: None,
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

    use super::{ParsedKey, STANDARD, parse_key};

    fn short_rsa(line: &str) -> bool {
        parse_key(line).is_some_and(|p| p.short_rsa)
    }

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
        // Given an RSA key, ECDSA keys that ssh-keygen made on each NIST curve, and a security
        // key on the P-256 key's point, each with every field of its wire format
        let point256 = wire_point(P256_KEY);
        let lines = [
            line("ssh-rsa", &[&[1, 0, 1], &[0, 0xc1, 0x22, 0x33]]),
            P256_KEY.to_owned(),
            P384_KEY.to_owned(),
            P521_KEY.to_owned(),
            line(
                "sk-ecdsa-sha2-nistp256@openssh.com",
                &[b"nistp256", &point256, b"ssh:"],
            ),
        ];

        // When each is parsed
        let parsed: Vec<bool> = lines.iter().map(|l| parse_key(l).is_some()).collect();

        // Then each is a key
        assert_eq!(parsed, [true; 5]);
    }

    const P256_KEY: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBJ/hNfdGUKryOgRsRfQJAD3oc/SDWYmEEttC/qs3rP3ilmJAsqLQxd5rVtDaE1odTWQ/ow04TNoooqg7BEsABuE=";
    const P384_KEY: &str = "ecdsa-sha2-nistp384 AAAAE2VjZHNhLXNoYTItbmlzdHAzODQAAAAIbmlzdHAzODQAAABhBDhwWvWWJTXI+liiOFpbms1jwcdWCNYOFu+rZi/nP9tRTrh//gohbKsMS8Q6uvTFiozAAwdrFK2YEc6QEFQhOrtWyvWvz8o2uVily1sRTAMBxYNOOmR09ESH6Gs6LUZ8HQ==";
    const P521_KEY: &str = "ecdsa-sha2-nistp521 AAAAE2VjZHNhLXNoYTItbmlzdHA1MjEAAAAIbmlzdHA1MjEAAACFBABoXU4PiGOcmD92KwOIUioIxziZq77YXrY+Pj0w0/QXWxhKxNoeowZRI5Iiu8sdaOONPcR9xPotTiEWQMzP8ioGmQHti3Fr9rEE+aXrj7oxxLok0R3JME2ER0SsRhwErA9SkvKAINczak3JfLboyBnWuxzCfJROMlFDwXgnpS+J/La3DA==";

    fn wire_point(key: &str) -> Vec<u8> {
        let blob = key.split_once(' ').map_or_default(|(_, b)| b);
        let bytes = STANDARD.decode(blob).unwrap_or_default();
        super::wire_strings(&bytes)
            .and_then(|f| f.get(2).map(|p| p.to_vec()))
            .unwrap_or_default()
    }

    #[test]
    fn an_off_curve_point_a_padded_integer_and_a_non_canonical_encoding_are_refused() {
        // Given the P-256 key with its point moved off the curve, an RSA exponent with a
        // redundant leading zero, and the P-256 key's blob with trailing bits set in its last
        // base64 character, which decodes to the same bytes
        let mut moved = wire_point(P256_KEY);
        if let Some(last) = moved.last_mut() {
            *last ^= 1;
        }
        let off_curve = line("ecdsa-sha2-nistp256", &[b"nistp256", &moved]);
        let padded = line("ssh-rsa", &[&[0, 1, 0, 1], &[0, 0xc1, 0x22, 0x33]]);
        let trailing = P256_KEY.replace("BuE=", "BuF=");

        // When each is parsed, and the canonical P-256 key
        let refused = [
            parse_key(&off_curve),
            parse_key(&padded),
            parse_key(&trailing),
        ];
        let canonical = parse_key(P256_KEY).map(|p| p.key);

        // Then the three are refused, and the canonical key keeps its own encoding
        assert!(refused.iter().all(Option::is_none), "{refused:?}");
        assert_eq!(canonical.as_deref(), Some(P256_KEY));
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
            Some(ParsedKey {
                key: ED25519.to_owned(),
                comment: Some("deploy at example".to_owned()),
                short_rsa: false,
            })
        );
    }

    #[test]
    fn a_key_whose_blob_names_another_type_or_an_unknown_type_is_refused() {
        // Given an ed25519 blob labelled as RSA, a DSA line, a blob that ends after its type
        // name, one with a byte past its key, RSA keys whose exponent is negative, even or
        // below 3 or whose modulus is zero, a private key header, garbage, two key lines, a
        // blob with more fields than any key type has, and a blob longer than 16 KiB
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
            format!("{ED25519}\n{P256_KEY}"),
            line("ssh-ed25519", &[&[7; 32], &[], &[], &[]]),
            format!("ssh-ed25519 {}", "A".repeat(16 * 1024 + 4)),
        ];

        // When each is parsed
        let parsed: Vec<_> = lines.iter().map(|l| parse_key(l)).collect();

        // Then none is a key
        assert!(parsed.iter().all(Option::is_none), "{parsed:?}");
    }
}
