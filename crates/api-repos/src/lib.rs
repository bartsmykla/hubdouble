mod activity;
mod admin;
mod codeowners;
mod graphql;
mod hooks;
mod markdown;
mod releases;
mod repos;
mod rules;

use std::sync::Arc;

use hubdouble_admin::Registrar;
use hubdouble_model::{Account, ApiError, Event, Grant, Repo, Requirement, Scope};
use hubdouble_store::{Accounts, Tx, TxMut};

pub use admin::DeletedRepos;

/// GitHub's `short_description_html` of the release `body` of `owner/repo` at `tag`, with `web`
/// as the web host, and whether it was cut, when no account, issue, commit or repository that
/// the body names exists.
#[must_use]
pub fn release_short_description(
    body: &str,
    web: &str,
    owner: &str,
    repo: &str,
    tag: &str,
) -> (String, bool) {
    let place = markdown::Place {
        web,
        owner,
        repo,
        tag,
    };
    markdown::short_description(body, &place, &markdown::Unknown)
}

/// Registers what this crate owns: tables, REST operations, GraphQL fields, ref subscribers, seed kinds
/// and admin routes.
pub fn register(r: &mut Registrar<'_>) {
    activity::register(r);
    repos::register(r);
    codeowners::register(r);
    rules::register(r);
    releases::register(r);
    hooks::register(r);
    graphql::register(r);
    admin::register(r);
}

const METADATA: Requirement = Requirement {
    any_of: &[Grant::read("metadata")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

const CONTENTS: Requirement = Requirement {
    any_of: &[Grant::read("contents")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

fn owner<'t>(tx: &'t Tx, repo: &Repo) -> Result<&'t Arc<Account>, ApiError> {
    tx.table::<Accounts>()
        .get(repo.owner_id)
        .ok_or_else(|| ApiError::internal("the repository has no owner"))
}

fn full_name(tx: &Tx, repo: &Repo) -> Result<String, ApiError> {
    Ok(format!("{}/{}", owner(tx, repo)?.login, repo.name))
}

fn emit(
    tx: &mut TxMut<'_>,
    name: &'static str,
    action: impl Into<Option<&'static str>>,
    repo_id: i64,
    sender_id: i64,
    payload: serde_json::Map<String, serde_json::Value>,
) {
    hubdouble_hooks::emit(
        tx,
        Event {
            name,
            action: action.into(),
            repo_id: Some(repo_id),
            org_id: None,
            sender_id,
            app_id: None,
            installation_id: None,
            payload,
        },
    );
}
