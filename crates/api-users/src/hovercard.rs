use std::sync::Arc;

use hubdouble_auth::{Actor, can_see, require_sso};
use hubdouble_model::{AccountKind, ApiError, Issue, Repo, Requirement, Scope};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Issues, Repos, Tx};
use serde::Serialize;

use crate::users::{builtin, leading_integer};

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

fn shown(tx: &Tx, actor: &Actor, repo: &Repo) -> bool {
    can_see(tx, actor, repo) && require_sso(tx, actor, repo).is_ok()
}

fn reachable<'t>(tx: &'t Tx, actor: &Actor, repo_id: i64) -> Result<&'t Repo, ApiError> {
    let repo = tx
        .table::<Repos>()
        .get(repo_id)
        .filter(|r| can_see(tx, actor, r))
        .ok_or_else(ApiError::not_found)?;
    require_sso(tx, actor, repo)?;
    Ok(repo)
}

fn subject<'t>(tx: &'t Tx, actor: &Actor, kind: &str, id: i64) -> Result<Subject<'t>, ApiError> {
    let issue = |found: Option<&'t Arc<Issue>>| {
        let issue = found.ok_or_else(ApiError::not_found)?;
        reachable(tx, actor, issue.repo_id)?;
        Ok(Subject::Issue(issue))
    };
    match kind {
        "organization" => tx
            .table::<Accounts>()
            .get(id)
            .filter(|a| a.kind == AccountKind::Organization)
            .map(|_| Subject::Organization)
            .ok_or_else(ApiError::not_found),
        "repository" => reachable(tx, actor, id).map(Subject::Repository),
        "issue" => issue(tx.table::<Issues>().get(id)),
        "pull_request" => issue(tx.table::<Issues>().by_alt_id(id)),
        _ => Err(ApiError::not_found()),
    }
}

fn earlier(tx: &Tx, actor: &Actor, opened: &Issue, within: impl Fn(&Repo) -> bool) -> bool {
    let repos = tx.table::<Repos>();
    tx.table::<Issues>()
        .iter()
        .filter(|i| {
            i.user_id == opened.user_id
                && i.id < opened.id
                && i.pull.is_some() == opened.pull.is_some()
        })
        .any(|i| {
            repos
                .get(i.repo_id)
                .is_some_and(|r| within(r) && shown(tx, actor, r))
        })
}

fn opened(tx: &Tx, actor: &Actor, issue: &Issue) -> Option<Context> {
    let repo = tx.table::<Repos>().get(issue.repo_id)?;
    let owner = tx.table::<Accounts>().get(repo.owner_id)?;
    let (what, octicon) = if issue.pull.is_some() {
        ("pull request", "git-pull-request")
    } else {
        ("issue", "issue-opened")
    };
    let first = if !earlier(tx, actor, issue, |_| true) {
        Some("ever".to_owned())
    } else if owner.kind == AccountKind::Organization {
        (!earlier(tx, actor, issue, |r| r.owner_id == owner.id))
            .then(|| format!("in @{}", owner.login))
    } else {
        (!earlier(tx, actor, issue, |r| r.id == repo.id))
            .then(|| format!("in {}/{}", owner.login, repo.name))
    };
    let message = match first {
        Some(first) => format!("Opened this {what} (their first {first})"),
        None => format!("Opened this {what}"),
    };
    Some(Context { message, octicon })
}

fn hovercard(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let actor = ctx.actor();
    let user_id = person(tx, ctx.param("username")?)?;
    let query = ctx.query();
    let mut contexts = Vec::new();
    match (query.get("subject_type"), query.get("subject_id")) {
        (_, None) => {}
        (None, Some(_)) => return Err(ApiError::not_found()),
        (Some(kind), Some(text)) => match subject(tx, actor, kind, leading_integer(text))? {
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
                    contexts.extend(opened(tx, actor, issue));
                }
            }
        },
    }
    Reply::json(&Hovercard { contexts })
}
