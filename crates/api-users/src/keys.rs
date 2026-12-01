use std::sync::Arc;

use http::StatusCode;
use hubdouble_model::{ApiError, FieldError, Grant, Requirement, Scope, Timestamp};
use hubdouble_render::Urls;
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Entity, Rows, Tx, TxMut};
use serde::{Serialize, Serializer};
use serde_json::Value;

use crate::followers::listed;
use crate::gpg;
use crate::ssh;
use crate::users::me;

const fn requirement(any_of: &'static [Grant], scopes: &'static [&'static str]) -> Requirement {
    Requirement {
        any_of,
        all_of: &[],
        scope: Scope::User,
        scopes,
    }
}

const READ: Requirement = requirement(
    &[Grant::read("keys")],
    &["admin:public_key", "read:public_key", "write:public_key"],
);
const WRITE: Requirement = requirement(
    &[Grant::write("keys")],
    &["admin:public_key", "write:public_key"],
);
const DELETE: Requirement = requirement(&[Grant::write("keys")], &["admin:public_key"]);
const SIGNING_READ: Requirement = requirement(
    &[Grant::read("git_signing_ssh_public_keys")],
    &[
        "admin:ssh_signing_key",
        "read:ssh_signing_key",
        "write:ssh_signing_key",
    ],
);
const SIGNING_WRITE: Requirement = requirement(
    &[Grant::write("git_signing_ssh_public_keys")],
    &["admin:ssh_signing_key", "write:ssh_signing_key"],
);
const SIGNING_DELETE: Requirement = requirement(
    &[Grant::write("git_signing_ssh_public_keys")],
    &["admin:ssh_signing_key"],
);

pub(crate) fn register(registry: &mut Registry) {
    registry.handle(
        "users/list-public-keys-for-user",
        Requirement::public(),
        |ctx| of_user(ctx, Use::Access),
    );
    registry.handle(
        "users/list-public-ssh-keys-for-authenticated-user",
        READ,
        |ctx| list(ctx, Use::Access),
    );
    registry.handle(
        "users/create-public-ssh-key-for-authenticated-user",
        WRITE,
        |ctx| create(ctx, Use::Access),
    );
    registry.handle(
        "users/get-public-ssh-key-for-authenticated-user",
        READ,
        |ctx| get(ctx, Use::Access),
    );
    registry.handle(
        "users/delete-public-ssh-key-for-authenticated-user",
        DELETE,
        |ctx| delete(ctx, Use::Access),
    );
    registry.handle(
        "users/list-ssh-signing-keys-for-user",
        Requirement::public(),
        |ctx| of_user(ctx, Use::Signing),
    );
    registry.handle(
        "users/list-ssh-signing-keys-for-authenticated-user",
        SIGNING_READ,
        |ctx| list(ctx, Use::Signing),
    );
    registry.handle(
        "users/create-ssh-signing-key-for-authenticated-user",
        SIGNING_WRITE,
        |ctx| create(ctx, Use::Signing),
    );
    registry.handle(
        "users/get-ssh-signing-key-for-authenticated-user",
        SIGNING_READ,
        |ctx| get(ctx, Use::Signing),
    );
    registry.handle(
        "users/delete-ssh-signing-key-for-authenticated-user",
        SIGNING_DELETE,
        |ctx| delete(ctx, Use::Signing),
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Use {
    Access,
    Signing,
}

impl Use {
    fn id_param(self) -> &'static str {
        match self {
            Use::Access => "key_id",
            Use::Signing => "ssh_signing_key_id",
        }
    }

    fn resource(self) -> &'static str {
        match self {
            Use::Access => "PublicKey",
            Use::Signing => "SshSigningKey",
        }
    }

    fn index(self, key: &str) -> String {
        match self {
            Use::Access => format!("a:{key}"),
            Use::Signing => format!("s:{key}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SshKey {
    pub(crate) id: i64,
    pub(crate) user_id: i64,
    pub(crate) used_for: Use,
    pub(crate) title: String,
    pub(crate) key: String,
    pub(crate) created_at: Timestamp,
    pub(crate) last_used: Option<Timestamp>,
}

impl Entity for SshKey {
    fn id(&self) -> i64 {
        self.id
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.user_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![self.used_for.index(&self.key)]
    }
}

pub(crate) type SshKeys = Rows<SshKey>;

/// A time as GitHub writes it for GPG keys and SSH signing keys, with milliseconds.
pub(crate) struct Millis(pub(crate) Timestamp);

impl Serialize for Millis {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let text = self.0.to_string();
        s.collect_str(&format_args!("{}.000Z", text.trim_end_matches('Z')))
    }
}

#[derive(Serialize)]
struct Full<'k> {
    key: &'k str,
    id: i64,
    url: String,
    title: &'k str,
    created_at: Timestamp,
    verified: bool,
    read_only: bool,
    last_used: Option<Timestamp>,
}

#[derive(Serialize)]
struct Simple<'k> {
    id: i64,
    key: &'k str,
    created_at: Timestamp,
    last_used: Option<Timestamp>,
}

#[derive(Serialize)]
struct Signing<'k> {
    id: i64,
    key: &'k str,
    title: &'k str,
    created_at: Millis,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Rendered<'k> {
    Full(Full<'k>),
    Simple(Simple<'k>),
    Signing(Signing<'k>),
}

fn signing(k: &SshKey) -> Rendered<'_> {
    Rendered::Signing(Signing {
        id: k.id,
        key: &k.key,
        title: &k.title,
        created_at: Millis(k.created_at),
    })
}

fn render<'k>(urls: &Urls, k: &'k SshKey) -> Rendered<'k> {
    match k.used_for {
        Use::Access => Rendered::Full(Full {
            key: &k.key,
            id: k.id,
            url: format!("{}/user/keys/{}", urls.api, k.id),
            title: &k.title,
            created_at: k.created_at,
            verified: true,
            read_only: false,
            last_used: k.last_used,
        }),
        Use::Signing => signing(k),
    }
}

fn render_public(k: &SshKey) -> Rendered<'_> {
    match k.used_for {
        Use::Access => Rendered::Simple(Simple {
            id: k.id,
            key: &k.key,
            created_at: k.created_at,
            last_used: k.last_used,
        }),
        Use::Signing => signing(k),
    }
}

fn held(tx: &Tx, user_id: i64, used_for: Use) -> Vec<&Arc<SshKey>> {
    tx.table::<SshKeys>()
        .children(user_id)
        .filter(|k| k.used_for == used_for)
        .collect()
}

fn of_user(ctx: &mut Ctx<'_>, used_for: Use) -> Result<Reply, ApiError> {
    let login = ctx.param("username")?;
    if gpg::is_web_flow(ctx.tx(), login) {
        return ctx.page(&[] as &[&Arc<SshKey>], |k| render_public(k));
    }
    let id = listed(ctx.tx(), login)?;
    ctx.page(&held(ctx.tx(), id, used_for), |k| render_public(k))
}

fn list(ctx: &mut Ctx<'_>, used_for: Use) -> Result<Reply, ApiError> {
    let id = me(ctx)?.id;
    ctx.page(&held(ctx.tx(), id, used_for), |k| render(ctx.urls(), k))
}

fn invalid_request(detail: &str) -> ApiError {
    ApiError::unprocessable(format!("Invalid request.\n\n{detail}"))
}

pub(crate) fn refused(resource: &str, field: &str, message: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: resource.to_owned(),
        field: field.to_owned(),
        code: "custom".to_owned(),
        message: Some(message.to_owned()),
        value: None,
    })
}

pub(crate) fn text(body: &Value, name: &str) -> Result<Option<String>, ApiError> {
    match body.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(invalid_request(&format!("\"{name}\" is not a string."))),
    }
}

pub(crate) fn object(ctx: &Ctx<'_>) -> Result<Value, ApiError> {
    let body: Value = ctx.body()?;
    if body.is_object() {
        Ok(body)
    } else {
        Err(invalid_request("The body is not an object."))
    }
}

pub(crate) fn required(body: &Value, name: &str) -> Result<String, ApiError> {
    text(body, name)?.ok_or_else(|| invalid_request(&format!("\"{name}\" wasn't supplied.")))
}

pub(crate) struct Added {
    pub(crate) title: Option<String>,
    pub(crate) key: String,
    pub(crate) last_used: Option<Timestamp>,
}

/// Stores a key for a user. A key that the same user already holds for the same use is
/// returned as it is when `update` is set, with the new title and time of last use.
pub(crate) fn add(
    tx: &mut TxMut<'_>,
    user_id: i64,
    used_for: Use,
    added: Added,
    update: bool,
    now: Timestamp,
) -> Result<Arc<SshKey>, ApiError> {
    let resource = used_for.resource();
    let parsed = ssh::parse(&added.key).ok_or_else(|| {
        refused(
            resource,
            "key",
            "key is invalid. You must supply a key in OpenSSH public key format",
        )
    })?;
    let existing = tx
        .table::<SshKeys>()
        .by_key(&used_for.index(&parsed.key))
        .cloned();
    let row = match existing {
        Some(row) if update && row.user_id == user_id => SshKey {
            title: added.title.unwrap_or_else(|| row.title.clone()),
            last_used: added.last_used.or(row.last_used),
            ..(*row).clone()
        },
        Some(_) => return Err(refused(resource, "key", "key is already in use")),
        None => SshKey {
            id: tx.next_id(),
            user_id,
            used_for,
            title: added
                .title
                .filter(|t| update || !t.trim().is_empty())
                .or(parsed.comment)
                .unwrap_or_default(),
            key: parsed.key,
            created_at: now,
            last_used: added.last_used,
        },
    };
    tx.table_mut::<SshKeys>().replace(row.clone())?;
    Ok(Arc::new(row))
}

fn create(ctx: &mut Ctx<'_>, used_for: Use) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let body = object(ctx)?;
    let added = Added {
        key: required(&body, "key")?,
        title: text(&body, "title")?,
        last_used: None,
    };
    let now = ctx.now();
    let row = add(ctx.tx_mut()?, user.id, used_for, added, false, now)?;
    Ok(Reply::json(&render(ctx.urls(), &row))?.status(StatusCode::CREATED))
}

fn mine(ctx: &Ctx<'_>, used_for: Use) -> Result<Arc<SshKey>, ApiError> {
    let user = me(ctx)?;
    let id = ctx.param_i64(used_for.id_param())?;
    ctx.tx()
        .table::<SshKeys>()
        .get(id)
        .filter(|k| k.user_id == user.id && k.used_for == used_for)
        .cloned()
        .ok_or_else(ApiError::not_found)
}

fn get(ctx: &mut Ctx<'_>, used_for: Use) -> Result<Reply, ApiError> {
    let row = mine(ctx, used_for)?;
    Reply::json(&render(ctx.urls(), &row))
}

fn delete(ctx: &mut Ctx<'_>, used_for: Use) -> Result<Reply, ApiError> {
    let row = mine(ctx, used_for)?;
    ctx.tx_mut()?.table_mut::<SshKeys>().remove(row.id);
    Ok(Reply::empty())
}

pub(crate) fn forget(tx: &mut TxMut<'_>, user_id: i64) {
    tx.table_mut::<SshKeys>().remove_children(user_id);
}
