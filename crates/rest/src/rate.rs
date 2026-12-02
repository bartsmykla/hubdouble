use hubdouble_model::Timestamp;

/// The REST API versions that the server accepts in `X-GitHub-Api-Version`, oldest first. A
/// request without the header is served as the first.
pub const API_VERSIONS: [&str; 2] = ["2022-11-28", "2026-03-10"];

const LIMIT: u32 = 5000;
const ANONYMOUS_LIMIT: u32 = 60;
const SEARCH_LIMIT: u32 = 30;
const ANONYMOUS_SEARCH_LIMIT: u32 = 10;
const HOUR: i64 = 3600;
const MINUTE: i64 = 60;

/// The counters of one rate limit resource, as the `X-RateLimit-*` headers of an answer and
/// `GET /rate_limit` both report them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimit {
    pub limit: u32,
    pub remaining: u32,
    pub used: u32,
    /// Unix seconds.
    pub reset: i64,
}

impl RateLimit {
    /// The counters of `resource` (`core`, `search` or `graphql`) after one request at `now`.
    /// `signed_in` says whether the request has credentials, and `semantic` whether it is a
    /// semantic or hybrid search, which keeps the anonymous search limit. An anonymous caller
    /// has no `graphql` allowance.
    #[must_use]
    pub fn after_request(
        resource: &str,
        signed_in: bool,
        semantic: bool,
        now: Timestamp,
    ) -> RateLimit {
        let (limit, window) = match resource {
            "search" if signed_in && !semantic => (SEARCH_LIMIT, MINUTE),
            "search" => (ANONYMOUS_SEARCH_LIMIT, MINUTE),
            "graphql" if !signed_in => (0, HOUR),
            _ if signed_in => (LIMIT, HOUR),
            _ => (ANONYMOUS_LIMIT, HOUR),
        };
        let used = limit.min(1);
        RateLimit {
            limit,
            remaining: limit - used,
            used,
            reset: now.unix() + window,
        }
    }
}
