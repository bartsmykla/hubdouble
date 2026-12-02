use http::StatusCode;
use hubdouble_model::ApiError;
use hubdouble_rest::{Ctx, Registry, Reply};
use serde::{Deserialize, Serialize};

use crate::{WRITE, view};

const DOCS: &str = "https://docs.github.com/rest/pulls/copilot-code-review#request-a-copilot-code-review-for-a-pull-request";

pub fn register(registry: &mut Registry) {
    registry.handle("pulls/request-copilot-code-review", WRITE, request);
}

#[derive(Deserialize)]
struct Request {
    #[serde(rename = "review_effort")]
    _review_effort: Option<String>,
}

#[derive(Serialize)]
struct Denied {
    message: &'static str,
    documentation_url: &'static str,
    status: &'static str,
    failure_reason: &'static str,
}

fn request(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    view::pull(ctx)?;
    let _: Option<Request> = ctx.body()?;
    let denied = Denied {
        message: "Copilot code review is not available for this repository.",
        documentation_url: DOCS,
        status: "422",
        failure_reason: "REPOSITORY_INELIGIBLE",
    };
    Ok(Reply::json(&denied)?.status(StatusCode::UNPROCESSABLE_ENTITY))
}
