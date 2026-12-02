use hubdouble_auth::can_see;
use std::sync::Arc;

use hubdouble_model::{AccountKind, ApiError, Issue, Repo, Requirement, Scope};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Issues, Repos, Tx};
use serde::Serialize;

use crate::users::builtin;

const CONTEXT: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[],
    all_of: &[],
    scopes: &["repo"],
};

pub(crate) fn register(registry: &mut Registry) {
    registry.handle("users/get-context-for-user", CONTEXT, hovercard);
}

#[derive(Serialize)]
struct Context {
    message: String,
    octicon: &'static str,
}

#[derive(Serialize)]
struct Hovercard {
    contexts: Vec<Context>,
}

enum Subject<'t> {
    Organization,
    Repository(&'t Repo),
    Issue(&'t Issue),
}

fn person(tx: &Tx, login: &str) -> Result<i64, ApiError> {
    match tx.table::<Accounts>().by_login(login) {
        Some(account) if account.kind == AccountKind::User => Ok(account.id),
        Some(_) => Err(ApiError::not_found()),
        None => builtin(tx, |a| {
            a.kind == AccountKind::User && a.login.eq_ignore_ascii_case(login)
        })
        .map(|a| a.id)
        .ok_or_else(ApiError::not_found),
    }
}

fn id(text: &str) -> Result<i64, ApiError> {
    text.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| text.parse().ok())
        .flatten()
        .ok_or_else(ApiError::not_found)
}

fn subject<'t>(ctx: &'t Ctx<'_>, kind: &str, id: i64) -> Result<Subject<'t>, ApiError> {
    let tx = ctx.tx();
    let visible = |repo_id: i64| {
        tx.table::<Repos>()
            .get(repo_id)
            .filter(|r| can_see(tx, ctx.actor(), r))
    };
    let issue = |found: Option<&'t Arc<Issue>>| {
        found
            .filter(|i| visible(i.repo_id).is_some())
            .map(|i| Subject::Issue(i))
    };
    let found = match kind {
        "organization" => tx
            .table::<Accounts>()
            .get(id)
            .filter(|a| a.kind == AccountKind::Organization)
            .map(|_| Subject::Organization),
        "repository" => visible(id).map(|r| Subject::Repository(r)),
        "issue" => issue(tx.table::<Issues>().get(id)),
        "pull_request" => issue(tx.table::<Issues>().by_alt_id(id)),
        _ => None,
    };
    found.ok_or_else(ApiError::not_found)
}

fn first_in_owner(tx: &Tx, opened: &Issue, owner_id: i64) -> bool {
    let pull = opened.pull.is_some();
    let issues = tx.table::<Issues>();
    tx.table::<Repos>()
        .children(owner_id)
        .flat_map(|r| issues.in_repo(r.id))
        .filter(|i| i.user_id == opened.user_id && i.pull.is_some() == pull)
        .all(|i| i.id >= opened.id)
}

fn opened(tx: &Tx, issue: &Issue) -> Option<Context> {
    let owner = tx
        .table::<Repos>()
        .get(issue.repo_id)
        .and_then(|r| tx.table::<Accounts>().get(r.owner_id))?;
    let (what, octicon) = if issue.pull.is_some() {
        ("pull request", "git-pull-request")
    } else {
        ("issue", "issue-opened")
    };
    let mut message = format!("Opened this {what}");
    if first_in_owner(tx, issue, owner.id) {
        message = format!("{message} (their first in @{})", owner.login);
    }
    Some(Context { message, octicon })
}

fn hovercard(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user_id = person(ctx.tx(), ctx.param("username")?)?;
    let query = ctx.query();
    let mut contexts = Vec::new();
    match (query.get("subject_type"), query.get("subject_id")) {
        (_, None) => {}
        (None, Some(_)) => return Err(ApiError::not_found()),
        (Some(kind), Some(text)) => match subject(ctx, kind, id(text)?)? {
            Subject::Organization => {}
            Subject::Repository(repo) => {
                if repo.owner_id == user_id {
                    contexts.push(Context {
                        message: "Owns this repository".to_owned(),
                        octicon: "repo",
                    });
                }
            }
            Subject::Issue(issue) => {
                if issue.user_id == user_id {
                    contexts.extend(opened(ctx.tx(), issue));
                }
            }
        },
    }
    Reply::json(&Hovercard { contexts })
}
