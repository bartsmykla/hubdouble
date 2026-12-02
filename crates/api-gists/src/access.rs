use std::sync::Arc;

use hubdouble_auth::Actor;
use hubdouble_model::{Account, ApiError, Token, TokenKind};
use hubdouble_rest::Ctx;
use hubdouble_store::Tx;

use crate::rows::{Gist, Gists};

pub(crate) const GET_DOCS: &str = "https://docs.github.com/rest/gists/gists#get-a-gist";

pub(crate) fn caller<'c>(ctx: &'c Ctx<'_>) -> Option<&'c Arc<Account>> {
    match ctx.actor() {
        Actor::User { user, .. } => Some(user),
        _ => None,
    }
}

pub(crate) fn signed_in<'c>(ctx: &'c Ctx<'_>) -> Result<&'c Arc<Account>, ApiError> {
    caller(ctx).ok_or_else(|| ApiError::new(401, "Requires authentication"))
}

fn without_gist_scope(token: &Token) -> bool {
    (token.kind != TokenKind::User || token.app_id.is_none())
        && !token.scopes.iter().any(|s| s == "gist")
}

/// Whether the caller reads the secret gists of `user_id`: that user, with a token that holds
/// the `gist` scope when it is a classic one, as the docs ask that scope "to read or write
/// gists on a user's behalf".
pub(crate) fn reads_secret_of(ctx: &Ctx<'_>, user_id: i64) -> bool {
    match ctx.actor() {
        Actor::User { user, token } => user.id == user_id && !without_gist_scope(token),
        _ => false,
    }
}

/// The signed-in user of a gist write. A classic token needs the `gist` scope, and GitHub
/// answers one without it `404` (the GitHub CLI's `HTTP 404: Not Found
/// (https://api.github.com/gists)`, max-sixty/tend issue 293) and names no scope (cli/cli pull
/// request 4513).
pub(crate) fn writer<'c>(ctx: &'c Ctx<'_>) -> Result<&'c Arc<Account>, ApiError> {
    match ctx.actor() {
        Actor::User { token, .. } if without_gist_scope(token) => Err(ApiError::not_found()),
        _ => signed_in(ctx),
    }
}

/// The gist of `key` in any case, as live `GET /gists/6CAD326836D38BD3A7AE` answers the gist
/// `6cad326836d38bd3a7ae` (2026-12-02); `404` with `docs` for none.
pub(crate) fn find_with<'t>(tx: &'t Tx, key: &str, docs: &str) -> Result<&'t Arc<Gist>, ApiError> {
    tx.table::<Gists>()
        .by_key(&key.to_ascii_lowercase())
        .ok_or_else(|| ApiError::not_found().with_docs(docs))
}

/// The docs of the operation, which live GitHub links from the `404` of a missing gist, as
/// `gists/0000.../commits`, `.../star` and `.../{sha}` answered (2026-12-02).
fn docs(operation_id: &str) -> &'static str {
    match operation_id {
        "gists/update" => "https://docs.github.com/rest/gists/gists#update-a-gist",
        "gists/delete" => "https://docs.github.com/rest/gists/gists#delete-a-gist",
        "gists/list-commits" => "https://docs.github.com/rest/gists/gists#list-gist-commits",
        "gists/get-revision" => "https://docs.github.com/rest/gists/gists#get-a-gist-revision",
        "gists/check-is-starred" => {
            "https://docs.github.com/rest/gists/gists#check-if-a-gist-is-starred"
        }
        "gists/star" => "https://docs.github.com/rest/gists/gists#star-a-gist",
        "gists/unstar" => "https://docs.github.com/rest/gists/gists#unstar-a-gist",
        _ => GET_DOCS,
    }
}

/// The gist of the request's `gist_id`; `404` with the operation's docs for none.
pub(crate) fn find<'c>(ctx: &'c Ctx<'_>) -> Result<&'c Arc<Gist>, ApiError> {
    find_with(ctx.tx(), ctx.param("gist_id")?, docs(ctx.operation_id()))
}

/// The gist of the signed-in writer: another user's gist is `404`, as GitHub hides it.
pub(crate) fn own(ctx: &Ctx<'_>) -> Result<Arc<Gist>, ApiError> {
    let user = writer(ctx)?.id;
    let gist = find(ctx)?;
    if gist.owner_id == user {
        Ok(Arc::clone(gist))
    } else {
        Err(ApiError::not_found().with_docs(docs(ctx.operation_id())))
    }
}
