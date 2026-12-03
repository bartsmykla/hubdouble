use std::sync::Arc;

use hubdouble_auth::{Actor, can_see, require_sso};
use hubdouble_model::{
    Account, AccountKind, ApiError, FieldError, Issue, Repo, Requirement, Scope, Timestamp,
};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Issues, Repos, Tx};
use serde::Serialize;

use crate::users::{builtin, leading_integer};

const NEW_ACCOUNT_SECONDS: i64 = 31 * 24 * 60 * 60;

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

fn person(tx: &Tx, login: &str) -> Result<(i64, Timestamp), ApiError> {
    match tx.table::<Accounts>().by_login(login) {
        Some(account) if account.kind == AccountKind::User => Ok((account.id, account.created_at)),
        Some(_) => Err(ApiError::not_found()),
        None => builtin(tx, |a| {
            a.kind == AccountKind::User && a.login.eq_ignore_ascii_case(login)
        })
        .map(|a| (a.id, a.created_at))
        .ok_or_else(ApiError::not_found),
    }
}

fn no_primary_subject() -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "User".to_owned(),
        field: "data".to_owned(),
        code: "unprocessable".to_owned(),
        message: Some("Could not find the primary subject".to_owned()),
        value: None,
    })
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
        "organization" => {
            let org = |a: &Account| a.id == id && a.kind == AccountKind::Organization;
            let stored = tx.table::<Accounts>().get(id).is_some_and(|a| org(a));
            if stored || tx.table::<Accounts>().get(id).is_none() && builtin(tx, org).is_some() {
                Ok(Subject::Organization)
            } else {
                Err(ApiError::not_found())
            }
        }
        "repository" => reachable(tx, actor, id).map(Subject::Repository),
        "issue" => match tx.table::<Issues>().by_alt_id(id) {
            Some(pull) if tx.table::<Issues>().get(id).is_none() => {
                reachable(tx, actor, pull.repo_id)?;
                Err(no_primary_subject())
            }
            _ => issue(tx.table::<Issues>().get(id)),
        },
        "pull_request" => issue(tx.table::<Issues>().by_alt_id(id)),
        _ => Err(ApiError::not_found()),
    }
}

#[derive(Default)]
struct Earlier {
    anywhere: bool,
    in_owner: bool,
    in_repo: bool,
}

fn earlier(tx: &Tx, actor: &Actor, opened: &Issue, repo: &Repo) -> Earlier {
    let repos = tx.table::<Repos>();
    let mut found = Earlier::default();
    let candidates = tx
        .table::<Issues>()
        .iter()
        .take_while(|i| i.id < opened.id)
        .filter(|i| i.user_id == opened.user_id && i.pull.is_some() == opened.pull.is_some());
    for issue in candidates {
        let Some(other) = repos.get(issue.repo_id) else {
            continue;
        };
        if !shown(tx, actor, other) {
            continue;
        }
        found.anywhere = true;
        found.in_owner |= other.owner_id == repo.owner_id;
        found.in_repo |= other.id == repo.id;
        if found.in_owner && found.in_repo {
            break;
        }
    }
    found
}

fn opened(tx: &Tx, actor: &Actor, issue: &Issue) -> Option<Context> {
    let repo = tx.table::<Repos>().get(issue.repo_id)?;
    let owner = tx.table::<Accounts>().get(repo.owner_id)?;
    let (what, octicon) = if issue.pull.is_some() {
        ("pull request", "git-pull-request")
    } else {
        ("issue", "issue-opened")
    };
    let found = earlier(tx, actor, issue, repo);
    let first = if !found.anywhere {
        Some("ever".to_owned())
    } else if owner.kind == AccountKind::Organization && !found.in_owner {
        Some(format!("in @{}", owner.login))
    } else {
        (!found.in_repo).then(|| format!("in {}/{}", owner.login, repo.name))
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
    let (user_id, joined) = person(tx, ctx.param("username")?)?;
    let query = ctx.query();
    let mut contexts = Vec::new();
    let owns = |repo_id: i64| {
        tx.table::<Repos>()
            .get(repo_id)
            .filter(|r| r.owner_id == user_id)
            .map(|_| Context {
                message: "Owns this repository".to_owned(),
                octicon: "repo",
            })
    };
    match (query.get("subject_type"), query.get("subject_id")) {
        (_, None) => {}
        (None, Some(_)) => return Err(ApiError::not_found()),
        (Some(kind), Some(text)) => match subject(tx, actor, kind, leading_integer(text))? {
            Subject::Organization => {}
            Subject::Repository(repo) => contexts.extend(owns(repo.id)),
            Subject::Issue(issue) => {
                if issue.user_id == user_id {
                    contexts.extend(opened(tx, actor, issue));
                }
                contexts.extend(owns(issue.repo_id));
            }
        },
    }
    if joined.plus_seconds(NEW_ACCOUNT_SECONDS) > ctx.now() {
        contexts.push(Context {
            message: "Joined GitHub this month".to_owned(),
            octicon: "rocket",
        });
    }
    Reply::json(&Hovercard { contexts })
}
