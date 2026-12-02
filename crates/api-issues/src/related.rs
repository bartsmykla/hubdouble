use http::StatusCode;
use hubdouble_model::ApiError;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Deleted, Entity, Repos, Rows, Tx, TxMut};
use serde::Deserialize;
use serde_json::Value;

use crate::relations::{
    self, Writer, issue_value, members, readable, readable_all, refuse_pull, writer,
};
use crate::shared::emit;

const ADDING: &str = "An error occurred while adding the related issue to the issue.";

/// A "relates to" relationship between two issues. It has no direction: it lists on both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    pub id: i64,
    pub issue_id: i64,
    /// The repository of `issue_id`.
    pub repo_id: i64,
    pub other_id: i64,
    pub other_repo_id: i64,
}

impl Entity for Relation {
    fn id(&self) -> i64 {
        self.id
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.issue_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![key(self.issue_id, self.other_id)]
    }
    fn references(&self) -> Vec<i64> {
        vec![self.other_id]
    }
}

/// Every relationship between two related issues.
pub type Relations = Rows<Relation>;

fn key(a: i64, b: i64) -> String {
    format!("{}:{}", a.min(b), a.max(b))
}

fn rows(tx: &Tx) -> Option<&Relations> {
    tx.try_table::<Relations>()
}

/// The issues related to `issue`, oldest relationship first.
fn related(tx: &Tx, issue: i64) -> Vec<i64> {
    let Some(rows) = rows(tx) else {
        return Vec::new();
    };
    let mut found: Vec<(i64, i64)> = rows
        .children(issue)
        .map(|r| (r.id, r.other_id))
        .chain(rows.referring(issue).map(|r| (r.id, r.issue_id)))
        .collect();
    found.sort_unstable();
    found.into_iter().map(|(_, other)| other).collect()
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (_, issue) = relations::path_issue(ctx)?;
    let issues = readable_all(ctx.tx(), ctx.actor(), related(ctx.tx(), issue.id));
    relations::page(ctx, &issues)
}

/// Sends `issue_relates_to`: one delivery with both issues when they share a repository, and
/// otherwise one to each repository with only its own issue, as GitHub's docs describe.
fn changed(
    tx: &mut TxMut<'_>,
    issue: (i64, i64),
    other: (i64, i64),
    sender: i64,
    action: &'static str,
) -> Result<(), ApiError> {
    let (issue_id, repo_id) = issue;
    let (other_id, other_repo_id) = other;
    let (Some(repo), Some(other_repo)) = (
        tx.table::<Repos>().get(repo_id).cloned(),
        tx.table::<Repos>().get(other_repo_id).cloned(),
    ) else {
        return Ok(());
    };
    if repo.id == other_repo.id {
        let payload = members(vec![
            ("issue_id", Value::from(issue_id)),
            ("issue", issue_value(tx, issue_id)?),
            ("related_issue_id", Value::from(other_id)),
            ("related_issue", issue_value(tx, other_id)?),
        ]);
        emit(tx, "issue_relates_to", action, &repo, sender, payload);
        return Ok(());
    }
    for (id, repo) in [(issue_id, repo), (other_id, other_repo)] {
        let payload = members(vec![
            ("issue_id", Value::from(id)),
            ("issue", issue_value(tx, id)?),
        ]);
        emit(tx, "issue_relates_to", action, &repo, sender, payload);
    }
    Ok(())
}

#[derive(Deserialize)]
struct Add {
    issue_id: i64,
}

/// Relates the issue of the path to the issue of `issue_id`, in any repository the caller can
/// read. The issue itself and a relationship that exists in either direction answer `422`.
pub(crate) fn add(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Writer {
        repo,
        issue,
        who,
        actor,
        urls,
    } = writer(ctx)?;
    let body: Add = ctx.body()?;
    let tx = ctx.tx_mut()?;
    let (other_repo, other) =
        readable(tx, &actor, body.issue_id).ok_or_else(ApiError::not_found)?;
    let refused = |reason: &str| ApiError::unprocessable(format!("{ADDING} {reason}"));
    refuse_pull(
        &issue,
        &format!("{ADDING} Pull requests may not have related issues"),
    )?;
    refuse_pull(
        &other,
        &format!("{ADDING} Pull requests may not be related issues"),
    )?;
    if other.id == issue.id {
        return Err(refused("Issue may not be related to itself"));
    }
    if rows(tx)
        .and_then(|t| t.by_key(&key(issue.id, other.id)))
        .is_some()
    {
        return Err(refused("Related issue has already been taken"));
    }
    let row = Relation {
        id: tx.next_id(),
        issue_id: issue.id,
        repo_id: repo.id,
        other_id: other.id,
        other_repo_id: other_repo.id,
    };
    tx.table_mut::<Relations>().insert(row)?;
    changed(
        tx,
        (issue.id, repo.id),
        (other.id, other_repo.id),
        who.account.id,
        "relates_to_added",
    )?;
    relations::located(tx, &urls, issue.id, StatusCode::CREATED)
}

/// Removes the relationship between the issue of the path and the issue of `issue_id`,
/// whichever of the two it was added on.
pub(crate) fn remove(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let other = ctx.param_i64("issue_id")?;
    let Writer {
        repo,
        issue,
        who,
        actor,
        urls,
    } = writer(ctx)?;
    let tx = ctx.tx_mut()?;
    let row = rows(tx)
        .and_then(|t| t.by_key(&key(issue.id, other)))
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    let (other_repo, _) = readable(tx, &actor, other).ok_or_else(ApiError::not_found)?;
    tx.table_mut::<Relations>().remove(row.id);
    changed(
        tx,
        (issue.id, repo.id),
        (other, other_repo.id),
        who.account.id,
        "relates_to_removed",
    )?;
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
    let id = repo.id;
    tx.table_mut::<Relations>()
        .remove_where(|r| r.repo_id == id || r.other_repo_id == id);
    Ok(())
}
