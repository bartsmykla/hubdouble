use std::sync::Arc;

use http::StatusCode;
use hubdouble_auth::repo_role;
use hubdouble_model::{Account, AccountKind, ApiError, Issue, Repo, RepoRole};
use hubdouble_render as r;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, IssueComments, Issues, Tx};
use serde::Deserialize;
use serde_json::Value;

use crate::issues::{Change, issue_by_number, view_reply};
use crate::shared::{invalid, page_or_empty, who};

const UNASSIGNABLE: &str = "User cannot be assigned to this issue.";

pub(crate) const MOST_ASSIGNEES: usize = 10;

pub(crate) fn assignable(tx: &Tx, repo: &Repo, login: &str) -> Option<i64> {
    let account = tx
        .table::<Accounts>()
        .by_login(login)
        .filter(|a| a.kind != AccountKind::Organization)?;
    repo_role(tx, account.id, repo).map(|_| account.id)
}

pub(crate) fn assignable_to(tx: &Tx, repo: &Repo, issue: &Issue, login: &str) -> Option<i64> {
    assignable(tx, repo, login).or_else(|| {
        let account = tx
            .table::<Accounts>()
            .by_login(login)
            .filter(|a| a.kind != AccountKind::Organization)?;
        tx.table::<IssueComments>()
            .children(issue.id)
            .any(|c| c.user_id == account.id)
            .then_some(account.id)
    })
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let tx = ctx.tx();
    let mut rows: Vec<&Arc<Account>> = tx
        .table::<Accounts>()
        .iter()
        .filter(|a| a.kind != AccountKind::Organization && repo_role(tx, a.id, &repo).is_some())
        .collect();
    rows.sort_by_cached_key(|a| a.login.to_lowercase());
    let urls = ctx.urls();
    page_or_empty(ctx, &rows, |a| r::SimpleUser::new(urls, a))
}

pub(crate) fn check(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    assignable(ctx.tx(), &repo, ctx.param("assignee")?)
        .map(|_| Reply::empty())
        .ok_or_else(ApiError::not_found)
}

pub(crate) fn check_on_issue(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let tx = ctx.tx();
    let issue = issue_by_number(tx, &repo, ctx.param_i64("issue_number")?)?;
    assignable_to(tx, &repo, &issue, ctx.param("assignee")?)
        .map(|_| Reply::empty())
        .ok_or_else(|| ApiError::new(404, UNASSIGNABLE))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Named {
    Login(String),
    Choice {
        login: String,
        #[serde(default)]
        suggest: bool,
    },
}

#[derive(Deserialize, Default)]
struct Logins {
    #[serde(default)]
    assignees: Vec<Named>,
}

fn logins(ctx: &Ctx<'_>, add: bool) -> Result<Vec<String>, ApiError> {
    if ctx.raw_body().is_empty() {
        return Ok(Vec::new());
    }
    let input: Logins = ctx.body::<Value>().and_then(|body| {
        if !body.is_object() {
            return Err(invalid("Issue", "assignees", "invalid"));
        }
        serde_json::from_value(body).map_err(|_| invalid("Issue", "assignees", "invalid"))
    })?;
    if !add
        && input
            .assignees
            .iter()
            .any(|named| matches!(named, Named::Choice { .. }))
    {
        return Err(invalid("Issue", "assignees", "invalid"));
    }
    Ok(input
        .assignees
        .into_iter()
        .filter_map(|named| match named {
            Named::Login(login)
            | Named::Choice {
                login,
                suggest: false,
            } => Some(login),
            Named::Choice { suggest: true, .. } => None,
        })
        .collect())
}

fn change(ctx: &mut Ctx<'_>, add: bool) -> Result<Reply, ApiError> {
    let logins = logins(ctx, add)?;
    let repo = ctx.repo()?.clone();
    let number = ctx.param_i64("issue_number")?;
    let who = who(ctx, &repo)?;
    let urls = ctx.urls().clone();
    let now = ctx.now();
    let (tx, git) = ctx.tx_mut_and_git()?;
    let old = issue_by_number(tx, &repo, number)?;
    let mut named: Vec<i64> = Vec::new();
    if who.can(RepoRole::Triage) {
        for login in &logins {
            let id = if add {
                assignable_to(tx, &repo, &old, login)
            } else {
                tx.table::<Accounts>().by_login(login).map(|a| a.id)
            };
            if let Some(id) = id.filter(|id| !named.contains(id)) {
                named.push(id);
            }
        }
    }
    named.retain(|id| old.assignee_ids.contains(id) != add);
    if add {
        named.truncate(MOST_ASSIGNEES.saturating_sub(old.assignee_ids.len()));
    }
    if named.is_empty() {
        return view_reply(tx, &urls, &repo, &old);
    }
    let mut issue = Issue::clone(&old);
    if add {
        issue.assignee_ids.extend(&named);
    } else {
        issue.assignee_ids.retain(|id| !named.contains(id));
    }
    issue.updated_at = now;
    let issue = Arc::new(issue);
    tx.table_mut::<Issues>().replace(issue.clone())?;
    Change::new(&repo, &who, git, now).assignees(tx, &issue, &named, add)?;
    view_reply(tx, &urls, &repo, &issue)
}

pub(crate) fn add(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    Ok(change(ctx, true)?.status(StatusCode::CREATED))
}

pub(crate) fn remove(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    change(ctx, false)
}
