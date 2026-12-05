use std::collections::BTreeSet;

use http::StatusCode;
use hubdouble_model::{ApiError, IssueState};
use hubdouble_render::IssueDependenciesSummary;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Deleted, Entity, Issues, Repos, Rows, Tx, TxMut};
use serde::Deserialize;
use serde_json::Value;

use crate::relations::{
    self, Writer, authorize_write, issue_value, members, readable, readable_all, refuse_pull,
    repo_value, shown_in, writer,
};
use crate::shared::emit;

const ADDING: &str = "An error occurred while adding the blocking issue to the issue.";
const ADD_DOCS: &str = "https://docs.github.com/rest/issues/issue-dependencies#add-a-dependency-an-issue-is-blocked-by";
const REMOVE_DOCS: &str = "https://docs.github.com/rest/issues/issue-dependencies#remove-dependency-an-issue-is-blocked-by";

/// One issue blocked by another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub id: i64,
    pub blocked_id: i64,
    /// The repository of the blocked issue.
    pub repo_id: i64,
    pub blocking_id: i64,
    pub blocking_repo_id: i64,
}

impl Entity for Dependency {
    fn id(&self) -> i64 {
        self.id
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.blocked_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![key(self.blocked_id, self.blocking_id)]
    }
    fn references(&self) -> Vec<i64> {
        vec![self.blocking_id]
    }
}

/// Every dependency, found by its blocked issue and by its blocking issue.
pub type Dependencies = Rows<Dependency>;

fn key(blocked: i64, blocking: i64) -> String {
    format!("{blocked}:{blocking}")
}

fn rows(tx: &Tx) -> Option<&Dependencies> {
    tx.try_table::<Dependencies>()
}

fn blockers(tx: &Tx, issue: i64) -> Vec<i64> {
    rows(tx).map_or_else(Vec::new, |t| {
        t.children(issue).map(|d| d.blocking_id).collect()
    })
}

fn blocked(tx: &Tx, issue: i64) -> Vec<i64> {
    rows(tx).map_or_else(Vec::new, |t| {
        t.referring(issue).map(|d| d.blocked_id).collect()
    })
}

/// GitHub's `issue_dependencies_summary`: `blocked_by` and `blocking` count the open issues on
/// the other side, and the totals count every one.
pub(crate) fn summary(tx: &Tx, issue: i64) -> IssueDependenciesSummary {
    let Some(rows) = rows(tx) else {
        return IssueDependenciesSummary::default();
    };
    let issues = tx.table::<Issues>();
    let open = |id: i64| issues.get(id).is_some_and(|i| i.state == IssueState::Open);
    let mut s = IssueDependenciesSummary::default();
    for d in rows.children(issue) {
        s.total_blocked_by += 1;
        s.blocked_by += i64::from(open(d.blocking_id));
    }
    for d in rows.referring(issue) {
        s.total_blocking += 1;
        s.blocking += i64::from(open(d.blocked_id));
    }
    s
}

pub(crate) fn list_blocked_by(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (_, issue) = relations::path_issue(ctx)?;
    let issues = readable_all(ctx.tx(), ctx.actor(), blockers(ctx.tx(), issue.id));
    relations::page(ctx, &issues)
}

pub(crate) fn list_blocking(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (_, issue) = relations::path_issue(ctx)?;
    let issues = readable_all(ctx.tx(), ctx.actor(), blocked(ctx.tx(), issue.id));
    relations::page(ctx, &issues)
}

fn blocks_already(tx: &Tx, from: i64, target: i64) -> bool {
    let mut seen = BTreeSet::new();
    let mut next = vec![from];
    while let Some(at) = next.pop() {
        if at == target {
            return true;
        }
        if seen.insert(at) {
            next.extend(blockers(tx, at));
        }
    }
    false
}

fn changed(tx: &mut TxMut<'_>, d: &Dependency, sender: i64, added: bool) -> Result<(), ApiError> {
    let (Some(blocked_repo), Some(blocking_repo)) = (
        tx.table::<Repos>().get(d.repo_id).cloned(),
        tx.table::<Repos>().get(d.blocking_repo_id).cloned(),
    ) else {
        return Ok(());
    };
    let blocked = issue_value(tx, d.blocked_id)?;
    let blocking = issue_value(tx, d.blocking_id)?;
    let (on_blocked, on_blocking) = if added {
        ("blocked_by_added", "blocking_added")
    } else {
        ("blocked_by_removed", "blocking_removed")
    };
    let mut payload = vec![
        ("blocked_issue_id", Value::from(d.blocked_id)),
        ("blocked_issue", blocked.clone()),
    ];
    if shown_in(&blocked_repo, &blocking_repo) {
        payload.push(("blocking_issue_id", Value::from(d.blocking_id)));
        payload.push(("blocking_issue", blocking.clone()));
        payload.push(("blocking_issue_repo", repo_value(tx, &blocking_repo)?));
    }
    emit(
        tx,
        "issue_dependencies",
        on_blocked,
        &blocked_repo,
        sender,
        members(payload),
    );
    let mut payload = Vec::new();
    if shown_in(&blocking_repo, &blocked_repo) {
        payload.push(("blocked_issue_id", Value::from(d.blocked_id)));
        payload.push(("blocked_issue", blocked));
        payload.push(("blocked_issue_repo", repo_value(tx, &blocked_repo)?));
    }
    payload.push(("blocking_issue_id", Value::from(d.blocking_id)));
    payload.push(("blocking_issue", blocking));
    let payload = members(payload);
    emit(
        tx,
        "issue_dependencies",
        on_blocking,
        &blocking_repo,
        sender,
        payload,
    );
    Ok(())
}

#[derive(Deserialize)]
struct Add {
    issue_id: i64,
}

/// Marks the issue of the path as blocked by the issue of `issue_id`, which may be in any
/// repository the caller can read. A dependency that exists already, an issue that blocks
/// itself and a dependency that would close a cycle answer `422`.
pub(crate) fn add(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    authorize_write(ctx, ADD_DOCS)?;
    let Writer {
        repo,
        issue,
        who,
        actor,
        urls,
    } = writer(ctx)?;
    let body: Add = ctx.body()?;
    let tx = ctx.tx_mut()?;
    let (blocking_repo, blocking) =
        readable(tx, &actor, body.issue_id).ok_or_else(ApiError::not_found)?;
    let refused =
        |reason: &str| ApiError::unprocessable(format!("{ADDING} Validation failed: {reason}"));
    refuse_pull(
        &issue,
        &format!("{ADDING} Pull requests may not have dependencies"),
    )?;
    refuse_pull(
        &blocking,
        &format!("{ADDING} Pull requests may not block issues"),
    )?;
    if blocking.id == issue.id {
        return Err(refused("Issue may not block itself"));
    }
    if rows(tx)
        .and_then(|t| t.by_key(&key(issue.id, blocking.id)))
        .is_some()
    {
        return Err(refused("Target issue has already been taken"));
    }
    if blocks_already(tx, blocking.id, issue.id) {
        return Err(refused(
            "this dependency would create a cycle where the target is already blocked by the source",
        ));
    }
    let row = Dependency {
        id: tx.next_id(),
        blocked_id: issue.id,
        repo_id: repo.id,
        blocking_id: blocking.id,
        blocking_repo_id: blocking_repo.id,
    };
    tx.table_mut::<Dependencies>().insert(row.clone())?;
    changed(tx, &row, who.account.id, true)?;
    relations::located(tx, &urls, issue.id, StatusCode::CREATED)
}

pub(crate) fn remove(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    authorize_write(ctx, REMOVE_DOCS)?;
    let blocking = ctx.param_i64("issue_id")?;
    let Writer {
        issue,
        who,
        actor,
        urls,
        ..
    } = writer(ctx)?;
    let tx = ctx.tx_mut()?;
    let row = rows(tx)
        .and_then(|t| t.by_key(&key(issue.id, blocking)))
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    readable(tx, &actor, blocking).ok_or_else(ApiError::not_found)?;
    tx.table_mut::<Dependencies>().remove(row.id);
    changed(tx, &row, who.account.id, false)?;
    relations::reply(tx, &urls, issue.id, StatusCode::OK)
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    let Deleted::Repo(repo) = deleted else {
        return Ok(());
    };
    let rows = tx.table::<Dependencies>();
    let blocking: Vec<i64> = relations::issues_in(tx, repo.id)
        .flat_map(|issue| rows.referring(issue).map(|d| d.id))
        .collect();
    let mut rows = tx.table_mut::<Dependencies>();
    rows.remove_in_repo(repo.id);
    rows.remove_all(blocking);
    Ok(())
}
