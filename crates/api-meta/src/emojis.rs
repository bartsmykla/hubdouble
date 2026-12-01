use hubdouble_model::ApiError;
use hubdouble_rest::{Ctx, JSON, Reply};

const EMOJIS: &str = include_str!("../data/emojis.json");

#[expect(clippy::unnecessary_wraps, reason = "a handler returns a Result")]
pub(crate) fn get(_: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    Ok(Reply::raw(JSON, EMOJIS))
}
