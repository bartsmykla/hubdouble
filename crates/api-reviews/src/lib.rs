use hubdouble_admin::Registrar;
use hubdouble_model::{ApiError, DOCS, FieldError, Grant, Requirement, Scope};
use hubdouble_rest::Reply;

mod anchors;
mod comments;
mod copilot;
mod events;
mod graphql;
mod reviewers;
mod reviews;
mod seed;
mod stale;
mod view;

pub use anchors::{Outdated, OutdatedAt};
pub use stale::{Baseline, Baselines};

const READ: Requirement = Requirement {
    any_of: &[Grant::read("pull_requests")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};
const WRITE: Requirement = Requirement {
    any_of: &[Grant::write("pull_requests")],
    all_of: &[],
    scopes: &["repo", "public_repo"],
    ..READ
};

pub fn register(r: &mut Registrar<'_>) {
    reviews::register(r.rest);
    comments::register(r.rest);
    reviewers::register(r.rest);
    copilot::register(r.rest);
    graphql::register(r.gql);
    r.store
        .register_table::<stale::Baselines>()
        .on_delete(stale::forget);
    r.store
        .register_table::<anchors::Starts>()
        .register_table::<anchors::OutdatedAt>()
        .on_delete(anchors::forget);
    r.git.on_ref_update(anchors::ref_changed);
    r.git.on_ref_update(stale::ref_changed);
    seed::register(r.admin);
}

fn invalid(resource: &str, field: &str, message: &str) -> ApiError {
    ApiError::unprocessable(message).with_error(FieldError {
        resource: resource.to_owned(),
        field: field.to_owned(),
        code: "invalid".to_owned(),
        message: None,
        value: None,
    })
}

fn documented(answer: Result<Reply, ApiError>, docs: &str) -> Result<Reply, ApiError> {
    answer.map_err(|e| {
        if e.documentation_url == DOCS {
            e.with_docs(docs)
        } else {
            e
        }
    })
}

fn shape_error(message: &str) -> ApiError {
    ApiError::unprocessable(format!("Invalid request.\n\n{message}"))
}

fn refuse_long_body(resource: &str, body: &str) -> Result<(), ApiError> {
    if hubdouble_model::body_too_long(body) {
        return Err(invalid(
            resource,
            "body",
            &hubdouble_model::body_too_long_message("Body"),
        ));
    }
    Ok(())
}
