use std::collections::BTreeMap;
use std::fmt::Write as _;

use chacha20::ChaCha20Rng;
use chacha20::rand_core::SeedableRng as _;
use http::StatusCode;
use hubdouble_admin::SeedCtx;
use hubdouble_model::{
    ACTIONS_APP_ID, ACTIONS_APP_SLUG, Access, Account, AccountKind, ApiError, App, Requirement,
    Timestamp, Webhook, node_id,
};
use hubdouble_render::Integration;
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Apps, Entity, Rows, TxMut};
use rsa::PrivateKey;
use rsa::pkcs1::EncodeRsaPrivateKey as _;
use rsa::pkcs8::{EncodePublicKey as _, LineEnding};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization as _;
use unicode_normalization::char::is_combining_mark;

use crate::web_url;

pub(crate) const CODE_SECONDS: i64 = 3600;

/// A manifest that a user submitted through GitHub's web flow, waiting for its App to be made
/// with the temporary `code` GitHub handed back to the redirect URL.
#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    pub id: i64,
    pub code: String,
    pub owner_id: i64,
    pub name: String,
    pub url: String,
    pub description: Option<String>,
    pub hook: Option<Webhook>,
    pub events: Vec<String>,
    pub permissions: BTreeMap<String, Access>,
    pub created_at: Timestamp,
    /// The PEM private key of the App the conversion makes.
    pub private_key_pem: String,
    pub public_key_pem: String,
}

impl Entity for Manifest {
    fn id(&self) -> i64 {
        self.id
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.owner_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![self.code.clone()]
    }
}

pub type Manifests = Rows<Manifest>;

pub(crate) fn register(registry: &mut Registry) {
    registry.handle("apps/create-from-manifest", Requirement::public(), convert);
}

fn slug(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.nfd() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !is_combining_mark(c) && !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn taken() -> ApiError {
    ApiError::unprocessable("Validation Failed")
}

fn derived(id: i64, code: &str, purpose: &str) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"hubdouble:app-manifest:");
    hash.update(id.to_be_bytes());
    hash.update(code.as_bytes());
    hash.update(b":");
    hash.update(purpose.as_bytes());
    hash.finalize().into()
}

fn hex(bytes: &[u8], len: usize) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out.truncate(len);
    out
}

const KEY_BITS: usize = 2048;

const NAME_CHARS: usize = 34;

struct Keys {
    private_pem: String,
    public_pem: String,
}

fn keys(id: i64, code: &str) -> Result<Keys, ApiError> {
    let fail = || ApiError::internal("Could not make the App's private key");
    let mut rng = ChaCha20Rng::from_seed(derived(id, code, "key"));
    let private = PrivateKey::new(&mut rng, KEY_BITS).map_err(|_| fail())?;
    let private_pem = private.to_pkcs1_pem(LineEnding::LF).map_err(|_| fail())?;
    let public_pem = private
        .to_public_key()
        .to_public_key_pem(LineEnding::LF)
        .map_err(|_| fail())?;
    Ok(Keys {
        private_pem: private_pem.to_string(),
        public_pem,
    })
}

fn convert(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let now = ctx.now();
    let manifest = ctx
        .tx()
        .table::<Manifests>()
        .by_key(ctx.param("code")?)
        .filter(|m| m.created_at <= now && now < m.created_at.plus_seconds(CODE_SECONDS))
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    let slug = slug(&manifest.name);
    let bot_login = format!("{slug}[bot]");
    let tx = ctx.tx();
    let apps = tx.table::<Apps>();
    let name_taken = apps
        .iter()
        .any(|a| a.name.eq_ignore_ascii_case(&manifest.name));
    let account_named = tx
        .table::<Accounts>()
        .by_login(&slug)
        .is_some_and(|a| a.id != manifest.owner_id);
    if slug.is_empty()
        || manifest.name.chars().count() > NAME_CHARS
        || account_named
        || Account::is_ghost(0, &slug)
        || slug.eq_ignore_ascii_case(ACTIONS_APP_SLUG)
        || name_taken
        || apps.by_slug(&slug).is_some()
        || tx.table::<Accounts>().by_login(&bot_login).is_some()
        || !Account::valid_login(&bot_login, AccountKind::Bot)
    {
        return Err(taken());
    }
    let owner = tx
        .table::<Accounts>()
        .get(manifest.owner_id)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    let keys = Keys {
        private_pem: manifest.private_key_pem.clone(),
        public_pem: manifest.public_key_pem.clone(),
    };
    let client_secret = hex(&derived(manifest.id, &manifest.code, "client_secret"), 40);
    let webhook_secret = hex(&derived(manifest.id, &manifest.code, "webhook_secret"), 40);
    let urls = ctx.urls().clone();
    let tx = ctx.tx_mut()?;
    let app = create(
        tx,
        &manifest,
        slug,
        bot_login,
        Secrets {
            client: client_secret.clone(),
            webhook: webhook_secret.clone(),
            keys: &keys,
        },
        now,
    )?;
    tx.table_mut::<Manifests>().remove(manifest.id);
    let mut answer = serde_json::to_value(Integration::new(&urls, &app, &owner))
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if let Some(fields) = answer.as_object_mut() {
        fields.insert("client_secret".into(), json!(client_secret));
        fields.insert(
            "webhook_secret".into(),
            json!(app.webhook.as_ref().and(Some(webhook_secret))),
        );
        fields.insert("pem".into(), json!(keys.private_pem));
    }
    Ok(Reply::json(&answer)?.status(StatusCode::CREATED))
}

struct Secrets<'k> {
    client: String,
    webhook: String,
    keys: &'k Keys,
}

fn create(
    tx: &mut TxMut<'_>,
    manifest: &Manifest,
    slug: String,
    bot_login: String,
    secrets: Secrets<'_>,
    now: Timestamp,
) -> Result<App, ApiError> {
    let id = match tx.next_id() {
        ACTIONS_APP_ID => tx.next_id(),
        id => id,
    };
    let bot_id = match tx.next_id() {
        id if Account::is_ghost(id, "") => tx.next_id(),
        id => id,
    };
    tx.table_mut::<Accounts>().insert(Account {
        id: bot_id,
        node_id: node_id::entity(node_id::BOT, bot_id),
        login: bot_login,
        kind: AccountKind::Bot,
        name: None,
        email: None,
        company: None,
        blog: None,
        location: None,
        bio: None,
        twitter_username: None,
        description: None,
        site_admin: false,
        verified_email: true,
        sso_enforced: false,
        app_id: Some(id),
        created_at: now,
        updated_at: now,
    })?;
    let app = App {
        id,
        node_id: node_id::entity(node_id::APP, id),
        slug,
        name: manifest.name.clone(),
        owner_id: manifest.owner_id,
        bot_id,
        description: manifest.description.clone(),
        external_url: manifest.url.clone(),
        client_id: format!("Iv23{id:016x}"),
        client_secret: secrets.client,
        public_key_pem: secrets.keys.public_pem.clone(),
        private_key_pem: Some(secrets.keys.private_pem.clone()),
        webhook: manifest.hook.as_ref().map(|hook| Webhook {
            secret: Some(secrets.webhook),
            ..hook.clone()
        }),
        permissions: manifest.permissions.clone(),
        events: manifest.events.clone(),
        device_flow: false,
        created_at: now,
        updated_at: now,
    };
    tx.table_mut::<Apps>().insert(app.clone())?;
    hubdouble_hooks::ping(tx, id);
    Ok(app)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HookSeed {
    url: String,
    #[serde(default = "yes")]
    active: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestSeed {
    name: String,
    url: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    hook_attributes: Option<HookSeed>,
    #[serde(default)]
    default_events: Vec<String>,
    #[serde(default)]
    default_permissions: BTreeMap<String, Access>,
    #[serde(default, rename = "redirect_url")]
    _redirect_url: Option<String>,
    #[serde(default, rename = "callback_urls")]
    _callback_urls: Vec<String>,
    #[serde(default, rename = "setup_url")]
    _setup_url: Option<String>,
    #[serde(default, rename = "public")]
    _public: bool,
    #[serde(default, rename = "request_oauth_on_install")]
    _request_oauth_on_install: bool,
    #[serde(default, rename = "setup_on_update")]
    _setup_on_update: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Seed {
    #[serde(default)]
    id: Option<i64>,
    code: String,
    owner: String,
    manifest: ManifestSeed,
    #[serde(default)]
    created_at: Option<Timestamp>,
}

pub(crate) fn seed(ctx: &mut SeedCtx<'_>, v: Value) -> Result<(), ApiError> {
    let s: Seed = serde_json::from_value(v).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    let m = s.manifest;
    if s.code.is_empty() || !s.code.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(ApiError::unprocessable(
            "code must be ASCII letters and digits",
        ));
    }
    if slug(&m.name).is_empty() {
        return Err(ApiError::unprocessable("name needs a letter or digit"));
    }
    if !web_url(&m.url) || m.hook_attributes.as_ref().is_some_and(|h| !web_url(&h.url)) {
        return Err(ApiError::unprocessable("Invalid URL"));
    }
    if m.default_permissions
        .keys()
        .any(|p| !hubdouble_auth::APP_PERMISSIONS.contains(&p.as_str()))
    {
        return Err(ApiError::unprocessable("Invalid App permission"));
    }
    let owner = ctx
        .tx
        .table::<Accounts>()
        .by_login(&s.owner)
        .filter(|a| a.kind != AccountKind::Bot)
        .ok_or_else(|| ApiError::unprocessable("No such account"))?
        .id;
    let now = ctx.clock.now();
    let expired = ctx
        .tx
        .table::<Manifests>()
        .by_key(&s.code)
        .filter(|m| now >= m.created_at.plus_seconds(CODE_SECONDS))
        .map(|m| m.id);
    if let Some(expired) = expired {
        ctx.tx.table_mut::<Manifests>().remove(expired);
    }
    let id = s.id.unwrap_or_else(|| ctx.tx.next_id());
    let created_at = s.created_at.unwrap_or(now);
    let keys = keys(id, &s.code)?;
    ctx.tx.table_mut::<Manifests>().insert(Manifest {
        private_key_pem: keys.private_pem,
        public_key_pem: keys.public_pem,
        id,
        code: s.code,
        owner_id: owner,
        name: m.name,
        url: m.url,
        description: m.description,
        hook: m.hook_attributes.map(|h| Webhook {
            url: h.url,
            secret: None,
            active: h.active,
        }),
        events: m.default_events,
        permissions: m.default_permissions,
        created_at,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_name_becomes_a_lowercase_slug_with_single_dashes() {
        // Given App names with spaces, punctuation and case
        // When each becomes a slug
        // Then runs of other characters are one dash and none ends the slug
        assert_eq!(slug("Octocat App"), "octocat-app");
        assert_eq!(slug("  My  App!! "), "my-app");
        assert_eq!(slug("CI/CD bot 2"), "ci-cd-bot-2");
        assert_eq!(slug("!!!"), "");
        assert_eq!(slug("My APp Näme"), "my-app-name");
    }
}
