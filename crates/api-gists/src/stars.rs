use hubdouble_model::{ApiError, Timestamp};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::TxMut;

use crate::access::{find, reads_secret_of, signed_in, writer};
use crate::params;
use crate::rows::{GistStar, GistStars, star_key};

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

pub(crate) fn check(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    params::check(ctx)?;
    let user = signed_in(ctx)?.id;
    let gist = find(ctx)?;
    let readable = gist.public || reads_secret_of(ctx, user);
    if readable
        && ctx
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
    params::check(ctx)?;
    let user = writer(ctx)?.id;
    let gist = find(ctx)?.id;
    let now = ctx.now();
    add(ctx.tx_mut()?, gist, user, now)?;
    Ok(Reply::empty())
}

pub(crate) fn unstar(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    params::check(ctx)?;
    let user = writer(ctx)?.id;
    let gist = find(ctx)?.id;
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
