use http::header::AUTHORIZATION;
use hubdouble_model::{ApiError, Timestamp};
use hubdouble_rest::{Ctx, RateLimit, Reply};
use serde::Serialize;

const HOUR: i64 = 3600;
const MINUTE: i64 = 60;

#[derive(Serialize, Clone, Copy)]
struct Rate {
    limit: u32,
    remaining: u32,
    reset: i64,
    used: u32,
}

impl From<RateLimit> for Rate {
    fn from(rate: RateLimit) -> Rate {
        Rate {
            limit: rate.limit,
            remaining: rate.remaining,
            reset: rate.reset,
            used: rate.used,
        }
    }
}

#[derive(Serialize)]
struct Resources {
    #[serde(skip_serializing_if = "Option::is_none")]
    actions_runner_registration: Option<Rate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code_scanning_autofix: Option<Rate>,
    code_search: Rate,
    core: Rate,
    #[serde(skip_serializing_if = "Option::is_none")]
    dependency_snapshots: Option<Rate>,
    graphql: Rate,
    integration_manifest: Rate,
    #[serde(skip_serializing_if = "Option::is_none")]
    scim: Option<Rate>,
    search: Rate,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_import: Option<Rate>,
}

#[derive(Serialize)]
struct Overview {
    resources: Resources,
    rate: Rate,
}

fn unused(limit: u32, window: i64, now: Timestamp) -> Rate {
    Rate {
        limit,
        remaining: limit,
        reset: now.unix() + window,
        used: 0,
    }
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let signed_in = ctx.headers().contains_key(AUTHORIZATION);
    let now = ctx.now();
    let applied = |resource| Rate::from(RateLimit::after_request(resource, signed_in, false, now));
    let core = applied("core");
    let only_signed_in = |limit, window| signed_in.then(|| unused(limit, window, now));
    Reply::json(&Overview {
        resources: Resources {
            actions_runner_registration: only_signed_in(10_000, HOUR),
            code_scanning_autofix: only_signed_in(10, MINUTE),
            code_search: if signed_in {
                unused(10, MINUTE, now)
            } else {
                core
            },
            core,
            dependency_snapshots: only_signed_in(100, MINUTE),
            graphql: applied("graphql"),
            integration_manifest: unused(5000, HOUR, now),
            scim: only_signed_in(15_000, HOUR),
            search: applied("search"),
            source_import: only_signed_in(100, MINUTE),
        },
        rate: core,
    })
}
