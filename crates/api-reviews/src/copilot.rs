use http::StatusCode;
use hubdouble_model::ApiError;
use hubdouble_rest::{Ctx, Registry, Reply};
use serde::Serialize;
use serde_json::Value;

use crate::{WRITE, view};

const DOCS: &str = "https://docs.github.com/rest/pulls/copilot-code-review#request-a-copilot-code-review-for-a-pull-request";

const EFFORTS: [&str; 4] = ["lite", "balanced", "max", "adaptive"];

pub fn register(registry: &mut Registry) {
    registry.handle("pulls/request-copilot-code-review", WRITE, request);
}

#[derive(Serialize)]
struct Denied {
    message: &'static str,
    documentation_url: &'static str,
    status: &'static str,
    failure_reason: &'static str,
}

fn effort(body: Option<Value>) -> Result<Option<String>, ApiError> {
    let invalid = |message: &str| ApiError::unprocessable(format!("Invalid request.\n\n{message}"));
    match body {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(mut fields)) => match fields.remove("review_effort") {
            None => Ok(None),
            Some(Value::String(effort)) => Ok(Some(effort)),
            Some(other) => Err(invalid(&format!(
                "For 'review_effort', {other} is not a string."
            ))),
        },
        Some(other) => Err(invalid(&format!("{other} is not an object."))),
    }
}

fn request(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    view::pull(ctx)?;
    let effort = effort(ctx.body()?)?;
    let denied = if effort.is_some_and(|e| !EFFORTS.contains(&e.as_str())) {
        Denied {
            message: "The requested review effort is not available. Available effort levels: none.",
            documentation_url: DOCS,
            status: "422",
            failure_reason: "INVALID_REVIEW_EFFORT",
        }
    } else {
        Denied {
            message: "Copilot code review is not available for this repository.",
            documentation_url: DOCS,
            status: "422",
            failure_reason: "REPOSITORY_INELIGIBLE",
        }
    };
    Ok(Reply::json(&denied)?.status(StatusCode::UNPROCESSABLE_ENTITY))
}
