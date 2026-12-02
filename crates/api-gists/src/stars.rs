use hubdouble_model::{ApiError, Timestamp};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::TxMut;

use crate::access::{find, find_with, signed_in, writer};

const CHECK_DOCS: &str = "https://docs.github.com/rest/gists/gists#check-if-a-gist-is-starred";
use crate::rows::{GistStar, GistStars, star_key};

/// Stars `gist_id` for `user_id` once; a second star keeps the first.
pub(crate) fn add(
    tx: &mut TxMut<'_>,
    gist_id: i64,
    user_id: i64,
    at: Timestamp,
) -> Result<(), ApiError> {
    if tx
        .table::<GistStars>()
        .by_key(&star_key(gist_id, user_id))
        .is_some()
    {
        return Ok(());
    }
    let id = tx.next_id();
    tx.table_mut::<GistStars>()
        .insert(GistStar {
            id,
            gist_id,
            user_id,
            starred_at: at,
        })
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(())
}

/// `204` when the caller starred the gist, else `404` with the empty object that the
/// description gives and live `GET /gists/{gist_id}/star` answers (2026-12-02); a missing gist
/// answers the usual `404` with this operation's docs, as live
/// `gists/00000000000000000000000000000000/star` does.
pub(crate) fn check(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = signed_in(ctx)?.id;
    let gist = find_with(ctx.tx(), ctx.param("gist_id")?, CHECK_DOCS)?;
    if ctx
        .tx()
        .table::<GistStars>()
        .by_key(&star_key(gist.id, user))
        .is_some()
    {
        Ok(Reply::empty())
    } else {
        Ok(Reply::json(&serde_json::Map::new())?.status(http::StatusCode::NOT_FOUND))
    }
}

pub(crate) fn star(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = writer(ctx)?.id;
    let gist = find(ctx.tx(), ctx.param("gist_id")?)?.id;
    let now = ctx.now();
    add(ctx.tx_mut()?, gist, user, now)?;
    Ok(Reply::empty())
}

pub(crate) fn unstar(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = writer(ctx)?.id;
    let gist = find(ctx.tx(), ctx.param("gist_id")?)?.id;
    let star = ctx
        .tx()
        .table::<GistStars>()
        .by_key(&star_key(gist, user))
        .map(|s| s.id);
    if let Some(star) = star {
        ctx.tx_mut()?.table_mut::<GistStars>().remove(star);
    }
    Ok(Reply::empty())
}
