use std::sync::Arc;

use http::{Method, StatusCode};
use hubdouble_admin::{Admin, AdminRequest, AdminResponse, SeedCtx, error_response, read_json};
use hubdouble_model::{ApiError, Timestamp};
use hubdouble_store::Accounts;
use serde::Deserialize;

use crate::blocks;
use crate::emails::{self, Seeded};
use crate::gpg;
use crate::keys::{self, Use};
use crate::social;
use crate::state::{self, Decision};

pub(crate) fn register(admin: &mut Admin) {
    admin.kind("oauth", oauth_kind);
    admin.kind("user_email", email_kind);
    admin.kind("user_key", |ctx, v| key_kind(ctx, v, Use::Access));
    admin.kind("user_ssh_signing_key", |ctx, v| {
        key_kind(ctx, v, Use::Signing)
    });
    admin.kind("user_gpg_key", gpg_key_kind);
    admin.kind("user_block", block_kind);
    admin.kind("user_social_account", social_account_kind);
    admin.route(
        Method::POST,
        "/oauth/device/{user_code}",
        Arc::new(|request| Box::pin(approve(request))),
    );
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OAuthSeed {
    default_user: String,
}

fn oauth_kind(ctx: &mut SeedCtx<'_>, v: serde_json::Value) -> Result<(), ApiError> {
    let s: OAuthSeed =
        serde_json::from_value(v).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    let user = state::person(&ctx.tx, &s.default_user)?.id;
    state::set_default_user(&mut ctx.tx, user)
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Visibility {
    Public,
    Private,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmailSeed {
    user: String,
    email: String,
    #[serde(default)]
    primary: bool,
    #[serde(default = "yes")]
    verified: bool,
    visibility: Option<Visibility>,
}

fn email_kind(ctx: &mut SeedCtx<'_>, v: serde_json::Value) -> Result<(), ApiError> {
    let s: EmailSeed =
        serde_json::from_value(v).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    let user = emails::holder(&ctx.tx, &s.user)?.clone();
    let now = ctx.clock.now();
    emails::seed(
        &mut ctx.tx,
        &user,
        Seeded {
            email: s.email,
            primary: s.primary,
            verified: s.verified,
            private: s.visibility.map(|v| matches!(v, Visibility::Private)),
        },
        now,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeySeed {
    user: String,
    key: String,
    title: Option<String>,
    last_used: Option<Timestamp>,
}

fn key_kind(ctx: &mut SeedCtx<'_>, v: serde_json::Value, used_for: Use) -> Result<(), ApiError> {
    let s: KeySeed =
        serde_json::from_value(v).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    if used_for == Use::Signing && s.last_used.is_some() {
        return Err(ApiError::unprocessable(
            "a signing key has no time of last use",
        ));
    }
    let user = state::person(&ctx.tx, &s.user)?.id;
    let now = ctx.clock.now();
    let added = keys::Added {
        title: s.title,
        key: s.key,
        last_used: s.last_used,
    };
    keys::add(&mut ctx.tx, user, used_for, added, true, now)?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GpgKeySeed {
    user: String,
    armored_public_key: String,
    name: Option<String>,
}

fn gpg_key_kind(ctx: &mut SeedCtx<'_>, v: serde_json::Value) -> Result<(), ApiError> {
    let s: GpgKeySeed =
        serde_json::from_value(v).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    let user = state::person(&ctx.tx, &s.user)?.id;
    let now = ctx.clock.now();
    let added = gpg::Added {
        name: s.name,
        armored_public_key: s.armored_public_key,
        web_flow: Some(
            ctx.git
                .web_flow_public_key()
                .map_err(|e| ApiError::internal(e.to_string()))?,
        ),
    };
    gpg::add(&mut ctx.tx, user, added, true, now)?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BlockSeed {
    user: String,
    blocked: String,
}

fn block_kind(ctx: &mut SeedCtx<'_>, v: serde_json::Value) -> Result<(), ApiError> {
    let s: BlockSeed =
        serde_json::from_value(v).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    let user = state::person(&ctx.tx, &s.user)?.id;
    let blocked = ctx
        .tx
        .table::<Accounts>()
        .by_login(&s.blocked)
        .ok_or_else(|| ApiError::unprocessable(format!("no account {}", s.blocked)))?
        .id;
    let now = ctx.clock.now();
    blocks::add(&mut ctx.tx, user, blocked, now)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SocialAccountSeed {
    user: String,
    url: String,
}

fn social_account_kind(ctx: &mut SeedCtx<'_>, v: serde_json::Value) -> Result<(), ApiError> {
    let s: SocialAccountSeed =
        serde_json::from_value(v).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    let user = state::person(&ctx.tx, &s.user)?.id;
    social::seed(&mut ctx.tx, user, &s.url)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    login: Option<String>,
    #[serde(default = "yes")]
    approve: bool,
}

fn yes() -> bool {
    true
}

async fn approve(request: AdminRequest) -> AdminResponse {
    let services = request.services.clone();
    let params = request.params.clone();
    let result = async {
        let value = read_json(request.request, services.config.max_body_bytes).await?;
        let input: Approval =
            serde_json::from_value(value).map_err(|e| ApiError::unprocessable(e.to_string()))?;
        let code = params
            .get("user_code")
            .ok_or_else(ApiError::not_found)?
            .to_owned();
        services.store.update(|tx| {
            let decision = if input.approve {
                Decision::Approved(state::signed_in(tx, input.login.as_deref(), None)?.id)
            } else {
                Decision::Denied
            };
            state::decide(tx, &code, decision, services.clock.now())
        })
    }
    .await;
    match result {
        Ok(()) => {
            let mut response = AdminResponse::default();
            *response.status_mut() = StatusCode::NO_CONTENT;
            response
        }
        Err(error) => error_response(&error),
    }
}
