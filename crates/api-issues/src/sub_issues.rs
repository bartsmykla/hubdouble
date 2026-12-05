use std::sync::Arc;

use http::StatusCode;
use hubdouble_auth::Actor;
use hubdouble_model::{ApiError, IssueState, Repo, Visibility};
use hubdouble_render::{SubIssuesSummary, Urls};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Deleted, Entity, Issues, Repos, Rows, Tx, TxMut};
use serde::Deserialize;
use serde_json::Value;

use crate::relations::{
    self, Writer, issue_value, may_change, members, readable, readable_all, refuse_pull,
    repo_value, shown_in, writer,
};
use crate::shared::{emit, full_name};

pub(crate) const MOST_SUB_ISSUES: usize = 100;
pub(crate) const MOST_LEVELS: usize = 8;

const ADDING: &str = "An error occurred while adding the sub-issue to the parent issue.";
const NO_PARENT: &str = "No parent issue found";
const ADD_DOCS: &str = "https://docs.github.com/rest/issues/sub-issues#add-sub-issue";
const REMOVE_DOCS: &str = "https://docs.github.com/rest/issues/sub-issues#remove-sub-issue";

/// The parent of a sub-issue, keyed by the sub-issue's ID: an issue has at most one parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubIssue {
    pub sub_issue_id: i64,
    /// The repository of the sub-issue.
    pub repo_id: i64,
    pub parent_id: i64,
    pub parent_repo_id: i64,
    /// The place of the sub-issue in its parent's list, lowest first.
    pub priority: i64,
}

impl Entity for SubIssue {
    fn id(&self) -> i64 {
        self.sub_issue_id
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.parent_id)
    }
}

/// The parent of each sub-issue.
pub type SubIssues = Rows<SubIssue>;

fn rows(tx: &Tx) -> Option<&SubIssues> {
    tx.try_table::<SubIssues>()
}

fn ordered(tx: &Tx, parent: i64) -> Vec<Arc<SubIssue>> {
    let mut subs: Vec<Arc<SubIssue>> =
        rows(tx).map_or_else(Vec::new, |t| t.children(parent).cloned().collect());
    subs.sort_unstable_by_key(|s| (s.priority, s.sub_issue_id));
    subs
}

/// GitHub's `sub_issues_summary`: every sub-issue, the closed ones whatever their reason, and
/// their share in whole percent, rounded down.
pub(crate) fn summary(tx: &Tx, parent: i64) -> SubIssuesSummary {
    let Some(rows) = rows(tx) else {
        return SubIssuesSummary::default();
    };
    let issues = tx.table::<Issues>();
    let (mut total, mut completed) = (0_i64, 0_i64);
    for s in rows.children(parent) {
        total += 1;
        if issues
            .get(s.sub_issue_id)
            .is_some_and(|i| i.state == IssueState::Closed)
        {
            completed += 1;
        }
    }
    SubIssuesSummary {
        total,
        completed,
        percent_completed: if total == 0 {
            0
        } else {
            completed * 100 / total
        },
    }
}

/// The API URL of the parent of `issue`, when it has one in the same repository or in a public
/// one: the form renders without a viewer, so a parent in another private repository stays out.
pub(crate) fn parent_url(tx: &Tx, urls: &Urls, issue: i64) -> Option<String> {
    let row = rows(tx)?.get(issue)?;
    let parent = tx.table::<Issues>().get(row.parent_id)?;
    let repo = tx.table::<Repos>().get(parent.repo_id)?;
    if repo.id != row.repo_id && repo.visibility != Visibility::Public {
        return None;
    }
    Some(format!(
        "{}/repos/{}/issues/{}",
        urls.api,
        full_name(tx, repo),
        parent.number
    ))
}

fn level(tx: &Tx, issue: i64) -> usize {
    let mut level = 1;
    let mut at = issue;
    while let Some(row) = rows(tx).and_then(|t| t.get(at)) {
        level += 1;
        at = row.parent_id;
        if level > MOST_LEVELS + 1 {
            break;
        }
    }
    level
}

fn height(tx: &Tx, issue: i64) -> usize {
    1 + rows(tx).map_or(0, |t| {
        t.children(issue)
            .map(|s| height(tx, s.sub_issue_id))
            .max()
            .unwrap_or(0)
    })
}

fn is_ancestor(tx: &Tx, ancestor: i64, of: i64) -> bool {
    let mut at = of;
    let mut steps = 0;
    while let Some(row) = rows(tx).and_then(|t| t.get(at)) {
        if row.parent_id == ancestor {
            return true;
        }
        at = row.parent_id;
        steps += 1;
        if steps > MOST_LEVELS {
            return false;
        }
    }
    false
}

fn refused(reason: &str) -> ApiError {
    ApiError::unprocessable(format!("{ADDING} {reason}"))
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (_, issue) = relations::path_issue(ctx)?;
    let tx = ctx.tx();
    let subs = readable_all(
        tx,
        ctx.actor(),
        ordered(tx, issue.id).iter().map(|s| s.sub_issue_id),
    );
    relations::page(ctx, &subs)
}

pub(crate) fn parent(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (_, issue) = relations::path_issue(ctx)?;
    let tx = ctx.tx();
    let no_parent = || ApiError::new(404, NO_PARENT);
    let row = rows(tx)
        .and_then(|t| t.get(issue.id))
        .ok_or_else(no_parent)?;
    readable(tx, ctx.actor(), row.parent_id).ok_or_else(no_parent)?;
    relations::reply(tx, ctx.urls(), row.parent_id, StatusCode::OK)
}

#[derive(Deserialize)]
struct Add {
    sub_issue_id: i64,
    #[serde(default)]
    replace_parent: Option<bool>,
}

fn changed(tx: &mut TxMut<'_>, row: &SubIssue, sender: i64, added: bool) -> Result<(), ApiError> {
    let (Some(parent_repo), Some(sub_repo)) = (
        tx.table::<Repos>().get(row.parent_repo_id).cloned(),
        tx.table::<Repos>().get(row.repo_id).cloned(),
    ) else {
        return Ok(());
    };
    let sub = issue_value(tx, row.sub_issue_id)?;
    let parent = issue_value(tx, row.parent_id)?;
    let (on_parent, on_sub) = if added {
        ("sub_issue_added", "parent_issue_added")
    } else {
        ("sub_issue_removed", "parent_issue_removed")
    };
    let mut payload = Vec::new();
    if shown_in(&parent_repo, &sub_repo) {
        payload.push(("sub_issue_id", Value::from(row.sub_issue_id)));
        payload.push(("sub_issue", sub.clone()));
        payload.push(("sub_issue_repo", repo_value(tx, &sub_repo)?));
    }
    payload.push(("parent_issue_id", Value::from(row.parent_id)));
    payload.push(("parent_issue", parent.clone()));
    emit(
        tx,
        "sub_issues",
        on_parent,
        &parent_repo,
        sender,
        members(payload),
    );
    let mut payload = Vec::new();
    if shown_in(&sub_repo, &parent_repo) {
        payload.push(("parent_issue_id", Value::from(row.parent_id)));
        payload.push(("parent_issue", parent));
        payload.push(("parent_issue_repo", repo_value(tx, &parent_repo)?));
    }
    payload.push(("sub_issue_id", Value::from(row.sub_issue_id)));
    payload.push(("sub_issue", sub));
    emit(
        tx,
        "sub_issues",
        on_sub,
        &sub_repo,
        sender,
        members(payload),
    );
    Ok(())
}

fn check_tree(tx: &Tx, parent: i64, sub: i64) -> Result<(), ApiError> {
    if sub == parent || is_ancestor(tx, sub, parent) {
        return Err(refused("Sub issue may not create a circular dependency"));
    }
    if rows(tx).map_or(0, |t| t.children(parent).count()) >= MOST_SUB_ISSUES {
        return Err(refused(
            "Parent issue may not have more than 100 sub-issues",
        ));
    }
    if level(tx, parent) + height(tx, sub) > MOST_LEVELS {
        return Err(refused(
            "Sub issue may not be nested more than 8 levels deep",
        ));
    }
    Ok(())
}

/// Adds an issue of a repository of the same owner as a sub-issue, last in the parent's list.
/// An issue that has another parent moves only with `replace_parent`, which sends the removal
/// from the old parent first.
pub(crate) fn add(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Writer {
        repo,
        issue: parent,
        who,
        actor,
        urls,
    } = writer(ctx)?;
    let body: Add = ctx.body()?;
    let tx = ctx.tx_mut()?;
    let (sub_repo, sub) =
        readable(tx, &actor, body.sub_issue_id).ok_or_else(ApiError::not_found)?;
    refuse_pull(
        &parent,
        &format!("{ADDING} Pull requests may not have sub-issues"),
    )?;
    refuse_pull(
        &sub,
        &format!("{ADDING} Pull requests may not be sub-issues"),
    )?;
    if sub_repo.owner_id != repo.owner_id {
        return Err(refused(
            "Sub issue must belong to the same repository owner as the parent issue",
        ));
    }
    changeable(tx, &actor, repo.id, &sub_repo, ADD_DOCS)?;
    let old = tx.table::<SubIssues>().get(sub.id).cloned();
    if let Some(old) = &old {
        if old.parent_id == parent.id {
            return Err(refused("Issue may not contain duplicate sub-issues"));
        }
        let old_repo = tx.table::<Repos>().get(old.parent_repo_id).cloned();
        if body.replace_parent != Some(true)
            || old_repo.is_none_or(|r| may_change(tx, &actor, &r, ADD_DOCS).is_err())
        {
            return Err(refused("Sub issue may only have one parent"));
        }
    }
    check_tree(tx, parent.id, sub.id)?;
    if let Some(old) = old {
        tx.table_mut::<SubIssues>().remove(old.sub_issue_id);
        changed(tx, &old, who.account.id, false)?;
    }
    let priority = ordered(tx, parent.id)
        .last()
        .map_or(0, |s| s.priority.saturating_add(1));
    let row = SubIssue {
        sub_issue_id: sub.id,
        repo_id: sub_repo.id,
        parent_id: parent.id,
        parent_repo_id: repo.id,
        priority,
    };
    tx.table_mut::<SubIssues>().insert(row.clone())?;
    changed(tx, &row, who.account.id, true)?;
    relations::located(tx, &urls, parent.id, StatusCode::CREATED)
}

#[derive(Deserialize)]
struct Remove {
    sub_issue_id: i64,
}

fn child_of(tx: &Tx, actor: &Actor, parent: i64, sub: i64) -> Result<Arc<SubIssue>, ApiError> {
    let row = rows(tx)
        .and_then(|t| t.get(sub))
        .filter(|row| row.parent_id == parent)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    readable(tx, actor, sub).ok_or_else(ApiError::not_found)?;
    Ok(row)
}

fn changeable(
    tx: &Tx,
    actor: &Actor,
    path_repo: i64,
    sub_repo: &Arc<Repo>,
    docs: &str,
) -> Result<(), ApiError> {
    if sub_repo.id == path_repo {
        return Ok(());
    }
    may_change(tx, actor, sub_repo, docs)
}

/// Removes a sub-issue from its parent. The answer is the parent with the summary it had before
/// the removal, as GitHub answers.
pub(crate) fn remove(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Writer {
        repo,
        issue: parent,
        who,
        actor,
        urls,
    } = writer(ctx)?;
    let body: Remove = ctx.body()?;
    let tx = ctx.tx_mut()?;
    let row = child_of(tx, &actor, parent.id, body.sub_issue_id)?;
    if let Some(sub_repo) = tx.table::<Repos>().get(row.repo_id).cloned() {
        changeable(tx, &actor, repo.id, &sub_repo, REMOVE_DOCS)?;
    }
    let answer = relations::located(tx, &urls, parent.id, StatusCode::OK)?;
    tx.table_mut::<SubIssues>().remove(row.sub_issue_id);
    changed(tx, &row, who.account.id, false)?;
    Ok(answer)
}

#[derive(Deserialize)]
struct Priority {
    #[serde(rename = "sub_issue_id")]
    moved: i64,
    #[serde(rename = "after_id")]
    after: Option<i64>,
    #[serde(rename = "before_id")]
    before: Option<i64>,
}

/// Moves a sub-issue right after or right before another sub-issue of the same parent.
pub(crate) fn reprioritize(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Writer {
        issue: parent,
        actor,
        urls,
        ..
    } = writer(ctx)?;
    let body: Priority = ctx.body()?;
    let tx = ctx.tx_mut()?;
    let moved = child_of(tx, &actor, parent.id, body.moved)?;
    let (anchor, after) = match (body.after, body.before) {
        (Some(id), None) => (id, true),
        (None, Some(id)) => (id, false),
        _ => {
            return Err(ApiError::unprocessable(
                "Either after_id or before_id must be specified, but not both",
            ));
        }
    };
    let mut order: Vec<Arc<SubIssue>> = ordered(tx, parent.id)
        .into_iter()
        .filter(|s| s.sub_issue_id != moved.sub_issue_id)
        .collect();
    let at = order
        .iter()
        .position(|s| s.sub_issue_id == anchor)
        .filter(|_| readable(tx, &actor, anchor).is_some())
        .ok_or_else(|| {
            ApiError::unprocessable("The positional sub-issue is not a sub-issue of this issue")
        })?;
    order.insert(if after { at + 1 } else { at }, moved);
    for (place, row) in order.iter().enumerate() {
        let priority = i64::try_from(place).unwrap_or(i64::MAX);
        if row.priority != priority {
            let mut row = SubIssue::clone(row);
            row.priority = priority;
            tx.table_mut::<SubIssues>().replace(row)?;
        }
    }
    relations::reply(tx, &urls, parent.id, StatusCode::OK)
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    let Deleted::Repo(repo) = deleted else {
        return Ok(());
    };
    let rows = tx.table::<SubIssues>();
    let under: Vec<i64> = relations::issues_in(tx, repo.id)
        .flat_map(|parent| rows.children(parent).map(|s| s.sub_issue_id))
        .collect();
    let mut rows = tx.table_mut::<SubIssues>();
    rows.remove_in_repo(repo.id);
    rows.remove_all(under);
    Ok(())
}
