use bytes::Bytes;
use http::header::CONTENT_TYPE;
use hubdouble_model::ApiError;
use hubdouble_rest::{Ctx, GithubMedia, JSON, Reply, Vnd, accept_header, ranked};

/// The content type of the answer when the `Accept` header names the GitHub media form `name`,
/// such as `raw` or `html`, as GitHub reads the header: the media types of its ranges in
/// GitHub's order, then the charset.
pub(crate) fn asked(ctx: &Ctx<'_>, name: &str) -> Option<String> {
    let accept = accept_header(ctx.headers())?;
    let named = GithubMedia::of(&accept, Vnd::of(ctx.operation_id()))
        .is_some_and(|media| media.params().any(|param| param == name));
    named.then(|| {
        let mut joined = String::new();
        for range in ranked(&accept) {
            if !joined.is_empty() {
                joined.push(',');
            }
            joined.push_str(range.media);
        }
        joined.push_str("; charset=utf-8");
        joined
    })
}

/// `200` with `body` under `content_type`.
///
/// # Errors
///
/// `500` when `content_type` is no header value.
pub(crate) fn typed(content_type: &str, body: impl Into<Bytes>) -> Result<Reply, ApiError> {
    Reply::raw(JSON, body).header(CONTENT_TYPE, content_type)
}
