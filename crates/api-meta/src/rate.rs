use std::collections::BTreeMap;

use http::HeaderName;
use http::header::{AUTHORIZATION, CACHE_CONTROL};
use hubdouble_model::ApiError;
use hubdouble_rest::{Ctx, RateLimit, Reply};
use serde::Serialize;

const RESET: HeaderName = HeaderName::from_static("x-ratelimit-reset");
const WITHOUT_RATE: &str = "2026-03-10";
const HOUR: i64 = 3600;
const MINUTE: i64 = 60;
const UNUSED_BY_ANYONE: [(&str, u32, i64); 1] = [("integration_manifest", 5000, HOUR)];
const UNUSED_WHEN_SIGNED_IN: [(&str, u32, i64); 11] = [
    ("actions_runner_registration", 10_000, HOUR),
    ("audit_log", 1750, HOUR),
    ("audit_log_streaming", 15, HOUR),
    ("code_scanning_autofix", 10, MINUTE),
    ("code_search", 10, MINUTE),
    ("copilot_usage_records", 1750, HOUR),
    ("dependency_sbom", 100, MINUTE),
    ("dependency_snapshots", 100, MINUTE),
    ("enterprise_token_inventory", 1750, HOUR),
    ("scim", 15_000, HOUR),
    ("source_import", 100, MINUTE),
];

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
struct Overview {
    resources: BTreeMap<&'static str, Rate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rate: Option<Rate>,
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let signed_in = ctx.headers().contains_key(AUTHORIZATION);
    let now = ctx.now();
    let applied = |resource| Rate::from(RateLimit::after_request(resource, signed_in, false, now));
    let core = applied("core");
    let mut resources = BTreeMap::from([
        ("core", core),
        ("graphql", applied("graphql")),
        ("search", applied("search")),
    ]);
    let signed_in_only: &[(&str, u32, i64)] = if signed_in {
        &UNUSED_WHEN_SIGNED_IN
    } else {
        resources.insert("code_search", core);
        &[]
    };
    for &(name, limit, window) in UNUSED_BY_ANYONE.iter().chain(signed_in_only) {
        resources.insert(
            name,
            Rate {
                limit,
                remaining: limit,
                reset: now.unix() + window,
                used: 0,
            },
        );
    }
    let removed = signed_in && ctx.header("x-github-api-version") == Some(WITHOUT_RATE);
    Reply::json(&Overview {
        resources,
        rate: (!removed).then_some(core),
    })?
    .header(CACHE_CONTROL, "no-cache")?
    .header(RESET, &core.reset.to_string())
}
