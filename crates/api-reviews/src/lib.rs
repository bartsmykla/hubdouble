use hubdouble_admin::Registrar;
use hubdouble_git::Git;
use hubdouble_model::{ApiError, FieldError, Grant, Requirement, Scope};
use hubdouble_store::TxMut;

mod anchors;
mod comments;
mod events;
mod graphql;
mod reviewers;
mod reviews;
mod seed;
mod stale;
mod view;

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

/// Moves each open pull request of `repo_id`, just unarchived, to its head branch with
/// [`hubdouble_api_pulls::unarchived`], and then moves its review threads and dismisses its
/// stale approvals as a push to that branch would have, by the sender that it names.
///
/// # Errors
///
/// A git error while it reads the branches, compares the heads or moves the refs.
pub fn unarchived(
    tx: &mut TxMut<'_>,
    git: &Git,
    repo_id: i64,
    sender: i64,
) -> Result<(), ApiError> {
    for (issue_id, change) in hubdouble_api_pulls::unarchived(tx, git, repo_id, sender)? {
        anchors::head_moved(tx, git, &change, Some(issue_id))?;
        if let Some(old) = change.old {
            stale::head_moved(tx, git, issue_id, change.sender, old)?;
        }
    }
    Ok(())
}

pub fn register(r: &mut Registrar<'_>) {
    reviews::register(r.rest);
    comments::register(r.rest);
    reviewers::register(r.rest);
    graphql::register(r.gql);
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
