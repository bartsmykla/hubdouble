use std::sync::Arc;

use hubdouble_auth::Actor;
use hubdouble_model::{Account, ApiError, TokenKind};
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

/// The signed-in user of a gist write. A classic token needs the `gist` scope, and GitHub
/// answers one without it `404` (the GitHub CLI's `HTTP 404: Not Found
/// (https://api.github.com/gists)`, max-sixty/tend issue 293) and names no scope (cli/cli pull
/// request 4513).
pub(crate) fn writer<'c>(ctx: &'c Ctx<'_>) -> Result<&'c Arc<Account>, ApiError> {
    match ctx.actor() {
        Actor::User { token, .. }
            if (token.kind != TokenKind::User || token.app_id.is_none())
                && !token.scopes.iter().any(|s| s == "gist") =>
        {
            Err(ApiError::not_found())
        }
        _ => signed_in(ctx),
    }
}

pub(crate) fn find<'t>(tx: &'t Tx, key: &str) -> Result<&'t Arc<Gist>, ApiError> {
    tx.table::<Gists>()
        .by_key(key)
        .ok_or_else(|| ApiError::not_found().with_docs(GET_DOCS))
}

/// The gist `key` of the signed-in writer: another user's gist is `404`, as GitHub hides it.
pub(crate) fn own(ctx: &Ctx<'_>, key: &str) -> Result<Arc<Gist>, ApiError> {
    let user = writer(ctx)?.id;
    let gist = find(ctx.tx(), key)?;
    if gist.owner_id == user {
        Ok(Arc::clone(gist))
    } else {
        Err(ApiError::not_found().with_docs(GET_DOCS))
    }
}
