use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Read as _;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::StatusCode;
use hubdouble_model::{Account, ApiError, FieldError, Grant, Requirement, Scope, Timestamp};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Entity, Rows, Tx, TxMut};
use pgp::armor::Dearmor;
use pgp::composed::{SignedPublicKey, SignedPublicKeyParser, SignedPublicSubKey};
use pgp::packet::{Packet, PacketParser, PacketTrait, Signature, SignatureType, SignatureVersion};
use pgp::ser::Serialize as _;
use pgp::types::{KeyDetails, PacketHeaderVersion, PublicParams, Tag};
use serde::Serialize;

use crate::emails::Verified;
use crate::followers::listed;
use crate::keys::{Millis, object, required, text};
use crate::users::me;

const READ: Requirement = Requirement {
    any_of: &[Grant::read("gpg_keys")],
    all_of: &[],
    scope: Scope::User,
    scopes: &["admin:gpg_key", "read:gpg_key", "write:gpg_key"],
};
const WRITE: Requirement = Requirement {
    any_of: &[Grant::write("gpg_keys")],
    all_of: &[],
    scope: Scope::User,
    scopes: &["admin:gpg_key", "write:gpg_key"],
};
const DELETE: Requirement = Requirement {
    any_of: &[Grant::write("gpg_keys")],
    all_of: &[],
    scope: Scope::User,
    scopes: &["admin:gpg_key"],
};

pub(crate) fn register(registry: &mut Registry) {
    registry.handle(
        "users/list-gpg-keys-for-user",
        Requirement::public(),
        of_user,
    );
    registry.handle("users/list-gpg-keys-for-authenticated-user", READ, list);
    registry.handle("users/create-gpg-key-for-authenticated-user", WRITE, create);
    registry.handle("users/get-gpg-key-for-authenticated-user", READ, get);
    registry.handle(
        "users/delete-gpg-key-for-authenticated-user",
        DELETE,
        delete,
    );
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "the capabilities and the revocation of a key are separate facts of GitHub's schema"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Material {
    pub(crate) id: i64,
    pub(crate) key_id: String,
    pub(crate) public_key: String,
    pub(crate) can_sign: bool,
    pub(crate) can_encrypt_comms: bool,
    pub(crate) can_encrypt_storage: bool,
    pub(crate) can_certify: bool,
    pub(crate) expires_at: Option<Timestamp>,
    pub(crate) revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GpgKey {
    pub(crate) user_id: i64,
    pub(crate) name: Option<String>,
    pub(crate) raw_key: String,
    pub(crate) emails: Vec<String>,
    pub(crate) created_at: Timestamp,
    pub(crate) primary: Material,
    pub(crate) subkeys: Vec<Material>,
}

impl Entity for GpgKey {
    fn id(&self) -> i64 {
        self.primary.id
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.user_id)
    }
    fn keys(&self) -> Vec<String> {
        std::iter::once(&self.primary)
            .chain(&self.subkeys)
            .map(|m| m.key_id.clone())
            .collect()
    }
}

pub(crate) type GpgKeys = Rows<GpgKey>;

#[derive(Debug, PartialEq, Eq)]
struct Read {
    emails: Vec<String>,
    primary: Material,
    subkeys: Vec<Material>,
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02X}");
    }
    out
}

fn packet(tag: Tag, key: &impl pgp::ser::Serialize) -> Option<String> {
    let mut out = Vec::with_capacity(key.write_len() + 6);
    PacketHeaderVersion::New
        .write_header(&mut out, tag, key.write_len())
        .ok()?;
    key.to_writer(&mut out).ok()?;
    Some(STANDARD.encode(out))
}

fn newest<'s>(
    signatures: impl IntoIterator<Item = &'s Signature>,
    kinds: &[SignatureType],
) -> Option<&'s Signature> {
    signatures
        .into_iter()
        .filter(|s| s.typ().is_some_and(|t| kinds.contains(&t)))
        .max_by_key(|s| s.created().map(pgp::types::Timestamp::as_secs))
}

fn supported(params: &PublicParams) -> bool {
    match params {
        PublicParams::RSA(_)
        | PublicParams::DSA(_)
        | PublicParams::Elgamal(_)
        | PublicParams::EdDSALegacy(_)
        | PublicParams::Ed25519(_)
        | PublicParams::X25519(_) => true,
        PublicParams::ECDSA(curve) => curve.is_supported(),
        PublicParams::ECDH(curve) => curve.is_supported(),
        _ => false,
    }
}

fn material(
    tag: Tag,
    key: &(impl KeyDetails + pgp::ser::Serialize),
    binding: Option<&Signature>,
    revoked: bool,
) -> Option<Material> {
    if !supported(key.public_params()) {
        return None;
    }
    let flags = binding.map(Signature::key_flags);
    let flag = |read: fn(&pgp::packet::KeyFlags) -> bool| flags.as_ref().is_some_and(read);
    let created = i64::from(key.created_at().as_secs());
    let expires_at = binding
        .and_then(Signature::key_expiration_time)
        .map(|d| i64::from(d.as_secs()))
        .filter(|secs| *secs > 0)
        .map(|secs| Timestamp(created + secs));
    Some(Material {
        id: 0,
        key_id: hex(key.legacy_key_id().as_ref()),
        public_key: packet(tag, key)?,
        can_sign: flag(pgp::packet::KeyFlags::sign),
        can_encrypt_comms: flag(pgp::packet::KeyFlags::encrypt_comms),
        can_encrypt_storage: flag(pgp::packet::KeyFlags::encrypt_storage),
        can_certify: flag(pgp::packet::KeyFlags::certify),
        expires_at,
        revoked,
    })
}

fn address(user_id: &str) -> Option<&str> {
    let text = user_id.trim();
    let (address, bracketed) = match text.rsplit_once('<') {
        Some((_, rest)) => (rest.split_once('>')?.0.trim(), true),
        None => (text, false),
    };
    let named = !address.is_empty() && (bracketed || address.contains('@'));
    (named && !address.contains(char::is_whitespace)).then_some(address)
}

const CERTIFICATIONS: &[SignatureType] = &[
    SignatureType::CertGeneric,
    SignatureType::CertPersona,
    SignatureType::CertCasual,
    SignatureType::CertPositive,
];

const ARMOR_START: &str = "-----BEGIN PGP PUBLIC KEY BLOCK-----";
const ARMOR_END: &str = "-----END PGP PUBLIC KEY BLOCK-----";

fn one_block(armored: &str) -> bool {
    let text = armored.trim();
    text.starts_with(ARMOR_START)
        && text.ends_with(ARMOR_END)
        && text.matches("-----BEGIN ").count() == 1
        && text.matches("-----END ").count() == 1
}

fn one_key(armored: &str) -> Option<SignedPublicKey> {
    if !one_block(armored) {
        return None;
    }
    let mut bytes = Vec::new();
    Dearmor::new(armored.as_bytes())
        .read_to_end(&mut bytes)
        .ok()?;
    let mut packets: Vec<Packet> = Vec::new();
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        let mut parser = PacketParser::new(rest);
        packets.push(parser.next()?.ok()?);
        rest = parser.into_inner();
    }
    let mut sent = packets
        .iter()
        .map(|p| p.to_bytes().ok())
        .collect::<Option<Vec<_>>>()?;
    let mut keys = SignedPublicKeyParser::from_packets(packets.into_iter().map(Ok).peekable());
    let key = keys.next()?.ok()?;
    if keys.next().is_some() {
        return None;
    }
    let mut kept = written(&key)?;
    sent.sort_unstable();
    kept.sort_unstable();
    (sent == kept).then_some(key)
}

fn written(key: &SignedPublicKey) -> Option<Vec<Vec<u8>>> {
    fn one(packet: &impl PacketTrait) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        packet.to_writer_with_header(&mut out).ok()?;
        Some(out)
    }
    let details = &key.details;
    let users = details
        .users
        .iter()
        .flat_map(|u| std::iter::once(one(&u.id)).chain(u.signatures.iter().map(one)));
    let attributes = details
        .user_attributes
        .iter()
        .flat_map(|a| std::iter::once(one(&a.attr)).chain(a.signatures.iter().map(one)));
    let subkeys = key
        .public_subkeys
        .iter()
        .flat_map(|s| std::iter::once(one(&s.key)).chain(s.signatures.iter().map(one)));
    std::iter::once(one(&key.primary_key))
        .chain(details.revocation_signatures.iter().map(one))
        .chain(details.direct_signatures.iter().map(one))
        .chain(users)
        .chain(attributes)
        .chain(subkeys)
        .collect()
}

struct Refused;

fn subkey(
    sub: &SignedPublicSubKey,
    own: &dyn Fn(&&Signature) -> bool,
) -> Result<Option<Material>, Refused> {
    let ours = || sub.signatures.iter().filter(|s| own(s));
    newest(ours(), &[SignatureType::SubkeyBinding]).ok_or(Refused)?;
    let current = |s: &&Signature| {
        matches!(
            s.version(),
            SignatureVersion::V4 | SignatureVersion::V5 | SignatureVersion::V6
        )
    };
    let Some(binding) = newest(ours().filter(current), &[SignatureType::SubkeyBinding]) else {
        return Ok(None);
    };
    let revoked = newest(ours(), &[SignatureType::SubkeyRevocation]).is_some();
    let m = material(Tag::PublicSubkey, &sub.key, Some(binding), revoked).ok_or(Refused)?;
    Ok((!(m.revoked && m.can_sign)).then_some(m))
}

fn read(armored: &str) -> Option<Read> {
    let key = one_key(armored)?;
    let own_key_id = key.primary_key.legacy_key_id();
    let own_fingerprint = key.primary_key.fingerprint();
    let own = |s: &&Signature| {
        let ids = s.issuer_key_id();
        let fingerprints = s.issuer_fingerprint();
        ids.contains(&&own_key_id)
            || fingerprints.contains(&&own_fingerprint)
            || ids.is_empty() && fingerprints.is_empty()
    };
    let users = &key.details.users;
    let revoked_user = |signatures: &[Signature]| {
        let at = |kinds: &[SignatureType]| {
            newest(signatures.iter().filter(own), kinds)
                .map(|s| s.created().map(pgp::types::Timestamp::as_secs))
        };
        let revoked = at(&[SignatureType::CertRevocation]);
        revoked.is_some() && revoked >= at(CERTIFICATIONS)
    };
    let certified =
        |signatures: &[Signature]| newest(signatures.iter().filter(own), CERTIFICATIONS).is_some();
    let mut emails: Vec<String> = Vec::new();
    let mut seen: HashSet<&[u8]> = HashSet::new();
    for user in users
        .iter()
        .filter(|u| certified(&u.signatures) && !revoked_user(&u.signatures))
    {
        let Some(email) = user.id.as_str().and_then(address) else {
            continue;
        };
        if seen.insert(user.id.id()) {
            emails.push(email.to_owned());
        }
    }
    emails.sort_by_key(|email| email.to_ascii_lowercase());
    let certifications: Vec<&Signature> = users
        .iter()
        .filter(|u| !revoked_user(&u.signatures))
        .filter_map(|u| newest(u.signatures.iter().filter(own), CERTIFICATIONS))
        .collect();
    let created = |s: &&&Signature| s.created().map(pgp::types::Timestamp::as_secs);
    let binding = certifications
        .iter()
        .filter(|s| s.is_primary())
        .max_by_key(created)
        .or_else(|| certifications.iter().max_by_key(created))
        .copied()
        .or_else(|| {
            newest(
                key.details.direct_signatures.iter().filter(own),
                &[SignatureType::Key],
            )
        });
    let primary = material(Tag::PublicKey, &key.primary_key, binding, false)?;
    let subkeys: Vec<Material> = key
        .public_subkeys
        .iter()
        .map(|sub| subkey(sub, &own))
        .collect::<Result<Vec<_>, _>>()
        .ok()?
        .into_iter()
        .flatten()
        .collect();
    if subkeys.iter().any(|m| m.key_id == primary.key_id) {
        return None;
    }
    let mut ids: HashSet<String> = HashSet::new();
    let subkeys: Vec<Material> = subkeys
        .into_iter()
        .filter(|m| ids.insert(m.key_id.clone()))
        .collect();
    Some(Read {
        emails,
        primary,
        subkeys,
    })
}

#[derive(Serialize)]
struct Email<'k> {
    email: &'k str,
    verified: bool,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "the fields of GitHub's GPG key schema"
)]
#[derive(Serialize)]
struct Rendered<'k> {
    id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'k str>,
    primary_key_id: Option<i64>,
    key_id: &'k str,
    raw_key: Option<&'k str>,
    public_key: &'k str,
    emails: Vec<Email<'k>>,
    subkeys: Vec<Rendered<'k>>,
    can_sign: bool,
    can_encrypt_comms: bool,
    can_encrypt_storage: bool,
    can_certify: bool,
    created_at: Millis,
    expires_at: Option<Millis>,
    revoked: bool,
}

fn part<'k>(key: &'k GpgKey, m: &'k Material) -> Rendered<'k> {
    Rendered {
        id: m.id,
        name: None,
        primary_key_id: Some(key.primary.id),
        key_id: &m.key_id,
        raw_key: None,
        public_key: &m.public_key,
        emails: Vec::new(),
        subkeys: Vec::new(),
        can_sign: m.can_sign,
        can_encrypt_comms: m.can_encrypt_comms,
        can_encrypt_storage: m.can_encrypt_storage,
        can_certify: m.can_certify,
        created_at: Millis(key.created_at),
        expires_at: m.expires_at.map(Millis),
        revoked: m.revoked,
    }
}

fn render<'k>(verified: &dyn Fn(&str) -> bool, key: &'k GpgKey) -> Rendered<'k> {
    Rendered {
        name: key.name.as_deref(),
        primary_key_id: None,
        raw_key: Some(&key.raw_key),
        emails: {
            let mut shown: HashSet<String> = HashSet::new();
            key.emails
                .iter()
                .map(|email| Email {
                    email,
                    verified: verified(email),
                })
                .filter(|e| !e.verified || shown.insert(e.email.to_ascii_lowercase()))
                .collect()
        },
        subkeys: key.subkeys.iter().map(|m| part(key, m)).collect(),
        ..part(key, &key.primary)
    }
}

fn page(ctx: &Ctx<'_>, user_id: i64) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let owner = tx
        .table::<Accounts>()
        .get(user_id)
        .map(|account| Verified::of(tx, account));
    let keys: Vec<&Arc<GpgKey>> = tx.table::<GpgKeys>().children(user_id).collect();
    let verified = |email: &str| owner.as_ref().is_some_and(|o| o.holds(email));
    ctx.page(&keys, |key| render(&verified, key))
}

const WEB_FLOW: &str = "web-flow";
const WEB_FLOW_KEY_ID: i64 = 3_040_729;
const WEB_FLOW_KEY_ADDED: Timestamp = Timestamp(1_705_428_837);

fn key_id(tx: &mut TxMut<'_>) -> i64 {
    match tx.next_id() {
        WEB_FLOW_KEY_ID => tx.next_id(),
        id => id,
    }
}

fn web_flow(ctx: &Ctx<'_>) -> Result<Reply, ApiError> {
    let raw_key = ctx
        .git()
        .web_flow_public_key()
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let read = read(&raw_key).ok_or_else(|| ApiError::internal("the web-flow key is no key"))?;
    let key = GpgKey {
        user_id: 0,
        name: None,
        raw_key,
        emails: read.emails,
        created_at: WEB_FLOW_KEY_ADDED,
        primary: Material {
            id: WEB_FLOW_KEY_ID,
            ..read.primary
        },
        subkeys: Vec::new(),
    };
    let keys = [&key];
    let verified = |_: &str| true;
    ctx.page(&keys, |key| render(&verified, key))
}

/// Whether a login names the `web-flow` user that hubdouble answers without a stored account.
pub(crate) fn is_web_flow(tx: &Tx, login: &str) -> bool {
    login.eq_ignore_ascii_case(WEB_FLOW) && tx.table::<Accounts>().by_login(login).is_none()
}

fn of_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let login = ctx.param("username")?;
    if is_web_flow(ctx.tx(), login) {
        return web_flow(ctx);
    }
    let id = listed(ctx.tx(), login)?;
    page(ctx, id)
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let id = me(ctx)?.id;
    page(ctx, id)
}

fn refused(errors: &[(Option<&str>, &str)]) -> ApiError {
    errors.iter().fold(
        ApiError::unprocessable("Validation Failed"),
        |error, (field, message)| {
            error.with_error(FieldError {
                resource: "GpgKey".to_owned(),
                field: field.unwrap_or_default().to_owned(),
                code: "custom".to_owned(),
                message: Some((*message).to_owned()),
                value: None,
            })
        },
    )
}

pub(crate) struct Added {
    pub(crate) name: Option<String>,
    pub(crate) armored_public_key: String,
    /// The armored key that signs the commits of the server, which no account may hold.
    pub(crate) web_flow: Option<String>,
}

/// Stores a GPG key for a user. A key that the same user already holds is returned as it is
/// when `update` is set, with the new name.
pub(crate) fn add(
    tx: &mut TxMut<'_>,
    user_id: i64,
    added: Added,
    update: bool,
    now: Timestamp,
) -> Result<Arc<GpgKey>, ApiError> {
    let Some(read) = read(&added.armored_public_key) else {
        return Err(refused(&[(None, "We got an error doing that.")]));
    };
    let duplicate = || {
        refused(&[
            (Some("key_id"), "key_id already exists"),
            (Some("public_key"), "public_key already exists"),
        ])
    };
    let signs_for_the_server =
        added
            .web_flow
            .as_deref()
            .and_then(self::read)
            .is_some_and(|server| {
                std::iter::once(&read.primary)
                    .chain(&read.subkeys)
                    .any(|m| m.key_id == server.primary.key_id)
            });
    if signs_for_the_server {
        return Err(duplicate());
    }
    let table = tx.table::<GpgKeys>();
    let mut holders = std::iter::once(&read.primary)
        .chain(&read.subkeys)
        .filter_map(|m| table.by_key(&m.key_id))
        .peekable();
    if let Some(existing) = holders.peek().copied().cloned() {
        let same = existing.user_id == user_id
            && existing.primary.key_id == read.primary.key_id
            && holders.all(|holder| holder.primary.id == existing.primary.id);
        if !(update && same) {
            let held: Vec<&str> = read
                .subkeys
                .iter()
                .filter(|m| table.by_key(&m.key_id).is_some())
                .map(|m| m.key_id.as_str())
                .collect();
            if table.by_key(&read.primary.key_id).is_some() || held.is_empty() {
                return Err(duplicate());
            }
            let message = format!(
                "The key was not added because one or more subkeys already exist: {}",
                held.join(", ")
            );
            return Err(refused(&[(None, &message)]));
        }
        let row = GpgKey {
            name: added.name.or_else(|| existing.name.clone()),
            ..(*existing).clone()
        };
        tx.table_mut::<GpgKeys>().replace(row.clone())?;
        return Ok(Arc::new(row));
    }
    let primary = Material {
        id: key_id(tx),
        ..read.primary
    };
    let subkeys = read
        .subkeys
        .into_iter()
        .map(|m| Material {
            id: key_id(tx),
            ..m
        })
        .collect();
    let row = GpgKey {
        user_id,
        name: added.name,
        raw_key: added.armored_public_key,
        emails: read.emails,
        created_at: now,
        primary,
        subkeys,
    };
    Ok(tx.table_mut::<GpgKeys>().insert(row)?)
}

fn create(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let body = object(ctx)?;
    let added = Added {
        armored_public_key: required(&body, "armored_public_key")?,
        name: text(&body, "name")?,
        web_flow: Some(
            ctx.git()
                .web_flow_public_key()
                .map_err(|e| ApiError::internal(e.to_string()))?,
        ),
    };
    let now = ctx.now();
    let row = add(ctx.tx_mut()?, user.id, added, false, now)?;
    let owner = Verified::of(ctx.tx(), &user);
    Ok(Reply::json(&render(&|email| owner.holds(email), &row))?.status(StatusCode::CREATED))
}

fn mine(ctx: &Ctx<'_>) -> Result<(Arc<Account>, Arc<GpgKey>), ApiError> {
    let user = me(ctx)?;
    let id = ctx.param_i64("gpg_key_id")?;
    let key = ctx
        .tx()
        .table::<GpgKeys>()
        .get(id)
        .filter(|k| k.user_id == user.id)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    Ok((user, key))
}

fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (user, key) = mine(ctx)?;
    let owner = Verified::of(ctx.tx(), &user);
    Reply::json(&render(&|email| owner.holds(email), &key))
}

fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (_, key) = mine(ctx)?;
    ctx.tx_mut()?.table_mut::<GpgKeys>().remove(key.primary.id);
    Ok(Reply::empty())
}

pub(crate) fn forget(tx: &mut TxMut<'_>, user_id: i64) {
    tx.table_mut::<GpgKeys>().remove_children(user_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    const RSA: &str = include_str!("../testdata/gpg/rsa-with-encryption-subkey.asc");
    const EXPIRING: &str = include_str!("../testdata/gpg/ed25519-expiring.asc");
    const CERTIFY_ONLY: &str = include_str!("../testdata/gpg/certify-only-with-signing-subkey.asc");
    const TWO_KEYS: &str = include_str!("../testdata/gpg/two-keys.asc");
    const PHOTO: &str = include_str!("../testdata/gpg/photo-between-user-ids.asc");
    const SAME_ADDRESS: &str = include_str!("../testdata/gpg/two-user-ids-one-address.asc");
    const REVOKED_SIGNING: &str = include_str!("../testdata/gpg/revoked-signing-subkey.asc");
    const REVOKED_SUBKEY: &str = include_str!("../testdata/gpg/revoked-encryption-subkey.asc");

    fn capabilities(m: &Material) -> [bool; 4] {
        [
            m.can_sign,
            m.can_certify,
            m.can_encrypt_comms,
            m.can_encrypt_storage,
        ]
    }

    fn with_packet(armored: &str, packet: &[u8]) -> String {
        let mut bytes = Vec::new();
        Dearmor::new(armored.as_bytes())
            .read_to_end(&mut bytes)
            .expect("armor");
        bytes.extend_from_slice(packet);
        format!("{ARMOR_START}\n\n{}\n{ARMOR_END}\n", STANDARD.encode(bytes))
    }

    fn first_byte(m: &Material) -> u8 {
        STANDARD.decode(&m.public_key).expect("base64")[0]
    }

    #[test]
    fn a_key_gives_the_ids_capabilities_and_addresses_that_gpg_lists_for_it() {
        // Given a key that `gpg --list-keys --with-colons` lists as 89CE0ADABFBCCDD3 with usage
        // `sc`, two user IDs and the encryption subkey 579B79C0963BA359
        // When it is read
        let key = read(RSA).expect("a key");

        // Then the primary key and the subkey have those IDs and capabilities, no expiry, and
        // each is one packet in the new format
        assert_eq!(key.primary.key_id, "89CE0ADABFBCCDD3");
        assert_eq!(capabilities(&key.primary), [true, true, false, false]);
        assert_eq!(key.primary.expires_at, None);
        assert_eq!(first_byte(&key.primary), 0xC6);
        assert_eq!(key.subkeys.len(), 1);
        assert_eq!(key.subkeys[0].key_id, "579B79C0963BA359");
        assert_eq!(capabilities(&key.subkeys[0]), [false, false, true, true]);
        assert_eq!(first_byte(&key.subkeys[0]), 0xCE);
        assert_eq!(key.emails, ["alice@example.com", "alice@work.example"]);
    }

    #[test]
    fn an_expiring_key_ends_when_gpg_says_it_expires() {
        // Given a key that gpg lists as D975ACFA85F452CD, created 1767225600 and expiring
        // 1830297600, with the subkey 02C97689D7B7445E of the same expiry
        // When it is read
        let key = read(EXPIRING).expect("a key");

        // Then both expire at that time
        assert_eq!(key.primary.key_id, "D975ACFA85F452CD");
        assert_eq!(key.primary.expires_at, Some(Timestamp(1_830_297_600)));
        assert_eq!(key.subkeys[0].key_id, "02C97689D7B7445E");
        assert_eq!(key.subkeys[0].expires_at, Some(Timestamp(1_830_297_600)));
        assert_eq!(key.emails, ["bob@example.com"]);
    }

    #[test]
    fn a_primary_key_that_only_certifies_leaves_signing_to_its_subkey() {
        // Given a key that gpg lists as A1AE74AD153D6256 with usage `c` and the signing subkey
        // F757692A8DBABE93
        // When it is read
        let key = read(CERTIFY_ONLY).expect("a key");

        // Then the primary key certifies and the subkey signs
        assert_eq!(key.primary.key_id, "A1AE74AD153D6256");
        assert_eq!(capabilities(&key.primary), [false, true, false, false]);
        assert_eq!(key.subkeys[0].key_id, "F757692A8DBABE93");
        assert_eq!(capabilities(&key.subkeys[0]), [true, false, false, false]);
        assert_eq!(key.emails, ["1003+carol@users.noreply.github.com"]);
    }

    #[test]
    fn a_key_with_a_photo_between_its_user_ids_is_read() {
        // Given a key that gpg writes as a user ID, a photo ID and a second user ID, the order
        // of a key that live GitHub serves (`users/jwiegley/gpg_keys`, 2026-12-01)
        // When it is read
        let key = read(PHOTO).expect("a key");

        // Then it is the key 86F082375B34E090 with both addresses
        assert_eq!(key.primary.key_id, "86F082375B34E090");
        assert_eq!(key.emails, ["gail@example.com", "gail@work.example"]);
    }

    #[test]
    fn a_subkey_that_the_key_revoked_is_revoked() {
        // Given a key that gpg lists as E221AC436BDA583C with the revoked encryption subkey
        // 1EA463CD6EA37C86 (`sub:r`) and the signing subkey DC12173E403E0973 (`sub:u`)
        // When it is read
        let key = read(REVOKED_SUBKEY).expect("a key");

        // Then only the revoked subkey is revoked
        assert_eq!(key.primary.key_id, "E221AC436BDA583C");
        assert!(!key.primary.revoked);
        let subkeys: Vec<(&str, bool)> = key
            .subkeys
            .iter()
            .map(|m| (m.key_id.as_str(), m.revoked))
            .collect();
        assert_eq!(
            subkeys,
            [("1EA463CD6EA37C86", true), ("DC12173E403E0973", false)]
        );
    }

    #[test]
    fn a_signing_subkey_that_the_key_revoked_is_not_listed() {
        // Given a key that gpg lists as 050B686AEEEAC970 with the revoked signing subkey
        // 57D9EB5FC8478C54 (`sub:r`, usage `s`) and the encryption subkey F652A76A9F6412AB
        // When it is read
        let key = read(REVOKED_SIGNING).expect("a key");

        // Then only the encryption subkey is listed, as live `users/grahamc/gpg_keys` leaves
        // out a revoked signing subkey (2026-12-02)
        let ids: Vec<&str> = key.subkeys.iter().map(|m| m.key_id.as_str()).collect();
        assert_eq!(ids, ["F652A76A9F6412AB"]);
    }

    #[test]
    fn a_subkey_with_only_a_revocation_is_refused() {
        // Given the key with the revoked encryption subkey, without that subkey's binding
        let mut bytes = Vec::new();
        Dearmor::new(REVOKED_SUBKEY.as_bytes())
            .read_to_end(&mut bytes)
            .expect("armor");
        let packets: Vec<Packet> = PacketParser::new(bytes.as_slice())
            .collect::<Result<_, _>>()
            .expect("packets");
        let subkey = packets
            .iter()
            .position(|p| p.tag() == Tag::PublicSubkey)
            .expect("a subkey packet");
        let mut kept = Vec::new();
        let mut in_first_subkey = false;
        for (i, packet) in packets.iter().enumerate() {
            if i == subkey {
                in_first_subkey = true;
            } else if packet.tag() != Tag::Signature {
                in_first_subkey = false;
            }
            let binding = matches!(packet, Packet::Signature(s)
                if s.typ() == Some(SignatureType::SubkeyBinding));
            if !(in_first_subkey && binding) {
                kept.extend(packet.to_bytes().expect("a packet"));
            }
        }
        let armored = format!("{ARMOR_START}\n\n{}\n{ARMOR_END}\n", STANDARD.encode(kept));

        // When it is read
        // Then it is refused, as the subkey has no binding signature
        assert_eq!(read(&armored), None);
    }

    #[test]
    fn each_user_id_with_an_address_gives_its_own_entry() {
        // Given a key that gpg lists as FAF48895AA5A5E45 with the user IDs
        // `Hana <hana@example.com>` and `Hana (work) <hana@example.com>`
        // When it is read
        let key = read(SAME_ADDRESS).expect("a key");

        // Then the address is listed once for each user ID, as live `users/jsha/gpg_keys`
        // lists five entries for four addresses (2026-12-02)
        assert_eq!(key.primary.key_id, "FAF48895AA5A5E45");
        assert_eq!(key.emails, ["hana@example.com", "hana@example.com"]);
    }

    #[test]
    fn a_subkey_held_twice_is_listed_once() {
        // Given carol's key with its subkey and binding signature written twice, as live
        // `users/brianmario/gpg_keys` holds a key (2026-12-02)
        let mut bytes = Vec::new();
        Dearmor::new(CERTIFY_ONLY.as_bytes())
            .read_to_end(&mut bytes)
            .expect("armor");
        let packets: Vec<Packet> = PacketParser::new(bytes.as_slice())
            .collect::<Result<_, _>>()
            .expect("packets");
        let subkey = packets
            .iter()
            .position(|p| p.tag() == Tag::PublicSubkey)
            .expect("a subkey packet");
        for packet in &packets[subkey..] {
            bytes.extend(packet.to_bytes().expect("a packet"));
        }
        let armored = format!("{ARMOR_START}\n\n{}\n{ARMOR_END}\n", STANDARD.encode(bytes));

        // When it is read
        let key = read(&armored).expect("a key");

        // Then the subkey is listed once, as GitHub lists it
        let ids: Vec<&str> = key.subkeys.iter().map(|m| m.key_id.as_str()).collect();
        assert_eq!(ids, ["F757692A8DBABE93"]);
    }

    #[test]
    fn a_text_that_is_not_one_armored_public_key_is_refused() {
        // Given two keys in one block, a cut key, a key with a second block or other text
        // around it, a key followed by a data, a secret key or a trust packet or a cut packet
        // header in its block, a key
        // of a private-use algorithm, an SSH key and texts that are no key
        let cut = &RSA[..RSA.len() / 2];
        let two_blocks = format!("{RSA}{EXPIRING}");
        let trailing = format!("{RSA}more text");
        let leading = format!("more text\n{RSA}");
        let with_data = with_packet(EXPIRING, &[0xCB, 8, b'b', 0, 0, 0, 0, 0, b'h', b'i']);
        let with_secret = with_packet(EXPIRING, &[0xC5, 1, 4]);
        let with_trust = with_packet(EXPIRING, &[0xCC, 1, 0]);
        let cut_header = with_packet(EXPIRING, &[0xCD, 0xFF]);
        let private_algorithm = format!(
            "{ARMOR_START}\n\n{}\n{ARMOR_END}\n",
            STANDARD.encode([0xC6, 8, 4, 0, 0, 0, 0, 100, 1, 2])
        );
        let refused = [
            TWO_KEYS,
            cut,
            &two_blocks,
            &trailing,
            &leading,
            &with_data,
            &with_secret,
            &with_trust,
            &private_algorithm,
            &cut_header,
            "",
            "not a key",
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINWPivR3v4/VnGq7wcJwBo6H+QTNJB9Ko5d1bHZtrQCH",
            "-----BEGIN PGP PUBLIC KEY BLOCK-----\n\n-----END PGP PUBLIC KEY BLOCK-----\n",
        ];

        for text in refused {
            // When it is read
            // Then it is no key
            assert_eq!(read(text), None, "{text}");
        }
    }

    #[test]
    fn a_new_key_never_gets_the_id_of_the_web_flow_key() {
        // Given a store whose next ID is the one that the web-flow key shows
        let store = hubdouble_store::StoreBuilder::new().build();

        // When a key ID is taken there
        let id = store
            .update(|tx| {
                tx.table_mut::<hubdouble_store::Counters>()
                    .bump(hubdouble_store::Sequence::Id, WEB_FLOW_KEY_ID - 1);
                Ok(key_id(tx))
            })
            .expect("an ID");

        // Then it is the one after
        assert_eq!(id, WEB_FLOW_KEY_ID + 1);
    }

    #[test]
    fn a_key_with_a_user_id_without_a_signature_is_refused() {
        // Given bob's key with one more user ID, without a signature, before its subkey
        let mut bytes = Vec::new();
        Dearmor::new(EXPIRING.as_bytes())
            .read_to_end(&mut bytes)
            .expect("armor");
        let packets: Vec<Packet> = PacketParser::new(bytes.as_slice())
            .collect::<Result<_, _>>()
            .expect("packets");
        let subkey = packets
            .iter()
            .position(|p| p.tag() == Tag::PublicSubkey)
            .expect("a subkey packet");
        let user_id = b"X <x@example.com>";
        let mut unsigned = vec![0xCD, u8::try_from(user_id.len()).expect("length")];
        unsigned.extend_from_slice(user_id);
        let mut written = Vec::new();
        for (i, packet) in packets.iter().enumerate() {
            if i == subkey {
                written.extend_from_slice(&unsigned);
            }
            written.extend(packet.to_bytes().expect("a packet"));
        }
        assert!(
            read(&format!(
                "{ARMOR_START}\n\n{}\n{ARMOR_END}\n",
                STANDARD.encode(&bytes)
            ))
            .is_some()
        );
        let armored = format!(
            "{ARMOR_START}\n\n{}\n{ARMOR_END}\n",
            STANDARD.encode(written)
        );

        // When it is read
        let key = read(&armored);

        // Then it is refused, as the reader leaves the user ID out of the key, so the address
        // cannot reach `emails`
        assert_eq!(key, None);
    }

    #[test]
    fn a_user_id_gives_its_address() {
        assert_eq!(address("Sam <sam@example.com>"), Some("sam@example.com"));
        assert_eq!(
            address("Sam (work) <sam@work.example> "),
            Some("sam@work.example")
        );
        assert_eq!(address("sam@example.com"), Some("sam@example.com"));
        assert_eq!(address("Sam"), None);
        assert_eq!(address("Sam <not an address>"), None);
        assert_eq!(address("Sam <>"), None);
        assert_eq!(address("Sam <sam-at-home>"), Some("sam-at-home"));
    }
}
