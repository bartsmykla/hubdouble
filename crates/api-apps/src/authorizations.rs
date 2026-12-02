use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hubdouble_auth::{
    AuthError, NarrowRequest, USER_TOKEN_TTL, equal_in_constant_time, has_sso, narrow, repo_role,
};
use hubdouble_model::{
    Access, Account, AccountKind, ApiError, App, Installation, Repo, Requirement, Timestamp, Token,
    TokenKind,
};
use hubdouble_render::SimpleUser;
use hubdouble_rest::{Ctx, Handler, Registry, Reply};
use hubdouble_store::{Accounts, Apps, Counters, Installations, Repos, Tokens, Tx, TxMut};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::admin::revoke_tokens;
use crate::events;
use crate::installations::{secret, selection};
use crate::user_installations::accessible;

pub(crate) fn register(registry: &mut Registry) {
    let operations: [(&str, Handler); 5] = [
        ("apps/check-token", check),
        ("apps/reset-token", reset),
        ("apps/delete-token", delete),
        ("apps/delete-authorization", delete_authorization),
        ("apps/scope-token", scope),
    ];
    for (operation, handler) in operations {
        registry.handle_authenticating(operation, Requirement::public(), handler);
    }
}

pub(crate) fn revoke(tx: &mut TxMut<'_>, app_id: i64, user: &Account) -> Result<(), ApiError> {
    revoke_tokens(tx, |token| {
        token.app_id == Some(app_id)
            && token.user_id == Some(user.id)
            && matches!(token.kind, TokenKind::User | TokenKind::Refresh)
    })?;
    events::authorization_revoked(tx, app_id, user)
}

fn basic(header: &str) -> Option<String> {
    let (scheme, rest) = header.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    String::from_utf8(STANDARD.decode(rest.trim()).ok()?).ok()
}

fn client(ctx: &Ctx<'_>) -> Result<Arc<App>, ApiError> {
    let credentials = ctx
        .header("authorization")
        .and_then(basic)
        .ok_or_else(|| ApiError::new(401, "Requires authentication"))?;
    let (id, secret) = credentials
        .split_once(':')
        .ok_or_else(ApiError::unauthorized)?;
    let app = ctx
        .tx()
        .table::<Apps>()
        .by_client_id(id)
        .filter(|app| equal_in_constant_time(secret.as_bytes(), app.client_secret.as_bytes()))
        .ok_or_else(ApiError::unauthorized)?;
    if ctx.param("client_id")? != app.client_id {
        return Err(ApiError::not_found());
    }
    Ok(app.clone())
}

#[derive(Deserialize)]
struct TokenBody {
    access_token: Option<String>,
}

fn object<T: DeserializeOwned>(ctx: &Ctx<'_>, fields: &[&str]) -> Result<T, ApiError> {
    let value: Value = ctx.body()?;
    let invalid =
        || ApiError::unprocessable("Invalid request.\n\nThe body does not match the schema.");
    let given = value.as_object().ok_or_else(invalid)?;
    if fields
        .iter()
        .any(|field| given.get(*field).is_some_and(Value::is_null))
    {
        return Err(invalid());
    }
    serde_json::from_value(value).map_err(|_| invalid())
}

fn supplied(access_token: Option<String>) -> Result<String, ApiError> {
    access_token.ok_or_else(|| {
        ApiError::unprocessable("Invalid request.\n\n\"access_token\" wasn't supplied.")
    })
}

fn held(tx: &Tx, app: &App, value: &str, now: Timestamp) -> Result<(Token, Account), ApiError> {
    let token = tx
        .table::<Tokens>()
        .by_value(value)
        .filter(|t| {
            t.kind == TokenKind::User
                && t.app_id == Some(app.id)
                && !t.revoked
                && t.expires_at.is_none_or(|at| at > now)
        })
        .ok_or_else(ApiError::not_found)?;
    let user = token
        .user_id
        .and_then(|id| tx.table::<Accounts>().get(id))
        .ok_or_else(ApiError::not_found)?;
    Ok((Token::clone(token), Account::clone(user)))
}

fn subject(ctx: &Ctx<'_>) -> Result<(Arc<App>, Token, Account), ApiError> {
    let app = client(ctx)?;
    let body: TokenBody = object(ctx, &["access_token"])?;
    let value = supplied(body.access_token)?;
    let (token, user) = held(ctx.tx(), &app, &value, ctx.now())?;
    Ok((app, token, user))
}

#[derive(Serialize)]
struct Authorization {
    id: i64,
    url: String,
    scopes: Vec<String>,
    token: String,
    token_last_eight: String,
    hashed_token: String,
    app: AuthorizedApp,
    note: Option<String>,
    note_url: Option<String>,
    updated_at: Timestamp,
    created_at: Timestamp,
    fingerprint: Option<String>,
    user: SimpleUser,
    installation: Option<ScopedInstallation>,
    expires_at: Option<Timestamp>,
}

#[derive(Serialize)]
struct AuthorizedApp {
    client_id: String,
    name: String,
    url: String,
}

#[derive(Serialize)]
struct ScopedInstallation {
    permissions: BTreeMap<String, Access>,
    repository_selection: &'static str,
    single_file_name: Option<String>,
    has_multiple_single_files: bool,
    single_file_paths: Vec<String>,
    repositories_url: String,
    account: SimpleUser,
}

fn scoped(
    ctx: &Ctx<'_>,
    token: &Token,
    installation: &Installation,
    app: &App,
) -> Result<ScopedInstallation, ApiError> {
    let account = ctx
        .tx()
        .table::<Accounts>()
        .get(installation.account_id)
        .ok_or_else(ApiError::not_found)?;
    let selection = selection(installation, token.repo_ids.as_deref());
    let account = SimpleUser::new(ctx.urls(), account);
    Ok(ScopedInstallation {
        permissions: effective(token, installation, app),
        repository_selection: selection.as_str(),
        single_file_name: None,
        has_multiple_single_files: false,
        single_file_paths: Vec::new(),
        repositories_url: format!("{}/user/repos", ctx.urls().api),
        account,
    })
}

fn effective(token: &Token, installation: &Installation, app: &App) -> BTreeMap<String, Access> {
    token
        .permissions
        .iter()
        .filter_map(|(name, level)| {
            if name == "metadata" {
                return Some((name.clone(), *level));
            }
            let held = if ACCOUNT_PERMISSIONS.contains(&name.as_str()) {
                let other = match name.as_str() {
                    "emails" => "email_addresses",
                    "email_addresses" => "emails",
                    same => same,
                };
                app.permissions.get(name).max(app.permissions.get(other))?
            } else {
                installation.permissions.get(name)?
            };
            Some((name.clone(), (*level).min(*held)))
        })
        .collect()
}

fn authorization(
    ctx: &Ctx<'_>,
    app: &App,
    token: &Token,
    user: &Account,
) -> Result<Authorization, ApiError> {
    let installation = token
        .installation_id
        .and_then(|id| ctx.tx().table::<Installations>().get(id))
        .map(|installation| scoped(ctx, token, installation, app))
        .transpose()?;
    let mut hashed_token = String::with_capacity(64);
    for byte in Sha256::digest(token.token.as_bytes()) {
        let _ = write!(hashed_token, "{byte:02x}");
    }
    let last_eight = token.token.len().saturating_sub(8);
    Ok(Authorization {
        id: token.id,
        url: format!("{}/authorizations/{}", ctx.urls().api, token.id),
        scopes: token.scopes.clone(),
        token: token.token.clone(),
        token_last_eight: token.token.get(last_eight..).unwrap_or_default().to_owned(),
        hashed_token,
        app: AuthorizedApp {
            client_id: app.client_id.clone(),
            name: app.name.clone(),
            url: app.external_url.clone(),
        },
        note: None,
        note_url: None,
        updated_at: token.created_at,
        created_at: token.created_at,
        fingerprint: None,
        user: SimpleUser::new(ctx.urls(), user),
        installation,
        expires_at: token.expires_at,
    })
}

fn check(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (app, token, user) = subject(ctx)?;
    Reply::json(&authorization(ctx, &app, &token, &user)?)
}

fn revoked(token: &Token) -> Token {
    Token {
        revoked: true,
        ..token.clone()
    }
}

fn issue(tx: &mut TxMut<'_>, like: &Token, now: Timestamp) -> Result<Token, ApiError> {
    let token = Token {
        id: tx.next_id(),
        token: secret("ghu_")?,
        expires_at: Some(now.plus_seconds(USER_TOKEN_TTL)),
        revoked: false,
        created_at: now,
        ..like.clone()
    };
    tx.table_mut::<Tokens>().insert(token.clone())?;
    Ok(token)
}

fn reset(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (app, old, user) = subject(ctx)?;
    let now = ctx.now();
    let permissions = old
        .installation_id
        .and_then(|id| ctx.tx().table::<Installations>().get(id))
        .map_or_else(|| old.permissions.clone(), |i| effective(&old, i, &app));
    let like = Token {
        permissions,
        ..old.clone()
    };
    let tx = ctx.tx_mut()?;
    tx.table_mut::<Tokens>().replace(revoked(&old))?;
    let token = issue(tx, &like, now)?;
    Reply::json(&authorization(ctx, &app, &token, &user)?)
}

fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (_, token, _) = subject(ctx)?;
    ctx.tx_mut()?
        .table_mut::<Tokens>()
        .replace(revoked(&token))?;
    Ok(Reply::empty())
}

fn delete_authorization(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (app, _, user) = subject(ctx)?;
    revoke(ctx.tx_mut()?, app.id, &user)?;
    Ok(Reply::empty())
}

const ACCOUNT_PERMISSIONS: &[&str] = &[
    "email_addresses",
    "emails",
    "followers",
    "git_ssh_keys",
    "gpg_keys",
    "installation_repositories",
    "profile",
    "starring",
];

const SCOPE_FIELDS: &[&str] = &[
    "access_token",
    "target",
    "target_id",
    "repositories",
    "repository_ids",
    "permissions",
];

#[derive(Deserialize)]
struct ScopeBody {
    access_token: Option<String>,
    target: Option<String>,
    target_id: Option<i64>,
    repositories: Option<Vec<String>>,
    repository_ids: Option<Vec<i64>>,
    permissions: Option<BTreeMap<String, Access>>,
}

fn reads(tx: &Tx, user_id: i64, repo: &Repo) -> bool {
    let enforced = tx
        .table::<Accounts>()
        .get(repo.owner_id)
        .is_some_and(|owner| owner.sso_enforced);
    repo_role(tx, user_id, repo).is_some() && (!enforced || has_sso(tx, user_id, repo.owner_id))
}

fn target<'t>(tx: &'t Tx, body: &ScopeBody) -> Result<&'t Arc<Account>, ApiError> {
    let accounts = tx.table::<Accounts>();
    let account = match (body.target_id, body.target.as_deref()) {
        (None, None) => return Err(ApiError::not_found()),
        (Some(id), name) => {
            let account = accounts.get(id).ok_or_else(ApiError::not_found)?;
            if name.is_some_and(|name| !name.eq_ignore_ascii_case(&account.login)) {
                return Err(ApiError::unprocessable(
                    "target and target_id name different accounts",
                ));
            }
            account
        }
        (None, Some(name)) => accounts.by_login(name).ok_or_else(ApiError::not_found)?,
    };
    if account.kind == AccountKind::Bot {
        return Err(ApiError::not_found());
    }
    Ok(account)
}

fn scope(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let app = client(ctx)?;
    let mut body: ScopeBody = object(ctx, SCOPE_FIELDS)?;
    let value = supplied(body.access_token.take())?;
    if body.target.is_none() && body.target_id.is_none() {
        return Err(ApiError::unprocessable(
            "Invalid request.\n\nNo subschema in \"anyOf\" matched.\n\"target\" wasn't supplied.\n\"target_id\" wasn't supplied.",
        ));
    }
    if body.repositories.is_some() && body.repository_ids.is_some() {
        return Err(ApiError::unprocessable(
            "repositories and repository_ids may not be specified together",
        ));
    }
    let now = ctx.now();
    let tx = ctx.tx();
    let (token, user) = held(tx, &app, &value, now)?;
    if token.installation_id.is_some() {
        return Err(ApiError::unprocessable(
            "The access token is already scoped",
        ));
    }
    let account = target(tx, &body)?;
    let installation = tx
        .table::<Installations>()
        .of(app.id, account.id)
        .filter(|i| accessible(tx, user.id, i))
        .ok_or_else(ApiError::not_found)?;
    if installation.suspended_at.is_some() {
        return Err(ApiError::forbidden("This installation has been suspended"));
    }
    let mut grant = Installation::clone(installation);
    grant
        .permissions
        .retain(|name, _| !ACCOUNT_PERMISSIONS.contains(&name.as_str()));
    for (name, level) in &app.permissions {
        if ACCOUNT_PERMISSIONS.contains(&name.as_str()) {
            grant.permissions.insert(name.clone(), *level);
        }
    }
    for (name, alias) in [("emails", "email_addresses"), ("email_addresses", "emails")] {
        if let Some(level) = grant.permissions.get(name).copied() {
            let held = grant.permissions.entry(alias.to_owned()).or_insert(level);
            *held = (*held).max(level);
        }
    }
    let mut narrowed = narrow(
        tx,
        &grant,
        &NarrowRequest {
            repositories: body.repositories.as_deref().unwrap_or_default(),
            repository_ids: body.repository_ids.as_deref().unwrap_or_default(),
            permissions: body.permissions.as_ref(),
        },
    )?;
    let repos = tx.table::<Repos>();
    let reachable = |id: &i64| {
        repos
            .get(*id)
            .is_some_and(|repo| !repo.is_private() || reads(tx, user.id, repo))
    };
    if !narrowed.repo_ids.iter().flatten().all(reachable) {
        return Err(AuthError::RepositoryNotAccessible.into());
    }
    if let Some(level) = narrowed.permissions.remove("emails") {
        let held = narrowed
            .permissions
            .entry("email_addresses".into())
            .or_insert(level);
        *held = (*held).max(level);
    }
    narrowed
        .permissions
        .entry("metadata".into())
        .or_insert(Access::Read);
    let owner_seeded = token.owner_seeded && tx.table::<Counters>().is_seeded(installation.id);
    let like = Token {
        owner_seeded,
        installation_id: Some(installation.id),
        repo_ids: narrowed.repo_ids,
        permissions: narrowed.permissions,
        ..token
    };
    let token = issue(ctx.tx_mut()?, &like, now)?;
    Reply::json(&authorization(ctx, &app, &token, &user)?)
}
