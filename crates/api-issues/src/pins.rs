use std::sync::Arc;

use hubdouble_model::{ApiError, Issue, IssueComment, Repo, RepoRole, Timestamp};
use hubdouble_render::Urls;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Deleted, Entity, IssueComments, Rows, Tx, TxMut};
use serde_json::{Map, Value};

use crate::comments::comment_and_issue;
use crate::shared::{
    Who, author, comment_view, emit, full_name, issue_view, json_of, payload_urls, to_value, who,
};

/// The pin of an issue comment, keyed by the comment ID. An issue has at most one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedComment {
    pub comment_id: i64,
    pub repo_id: i64,
    pub issue_id: i64,
    pub pinned_by: i64,
    pub pinned_at: Timestamp,
}

impl Entity for PinnedComment {
    fn id(&self) -> i64 {
        self.comment_id
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.issue_id)
    }
}

/// The pinned comment of each issue.
pub type PinnedComments = Rows<PinnedComment>;

/// GitHub's `pin` of a comment: `{"pinned_at", "pinned_by"}`, or `null`.
pub(crate) fn pin_of(tx: &Tx, urls: &Urls, comment_id: i64) -> Value {
    tx.try_table::<PinnedComments>()
        .and_then(|t| t.get(comment_id))
        .map_or(Value::Null, |p| {
            let mut pin = Map::with_capacity(2);
            pin.insert("pinned_at".to_owned(), json_of(&p.pinned_at));
            pin.insert(
                "pinned_by".to_owned(),
                json_of(&author(tx, urls, p.pinned_by)),
            );
            Value::Object(pin)
        })
}

/// The comment pinned on `issue`, if any.
pub(crate) fn pinned_on(tx: &Tx, issue_id: i64) -> Option<Arc<IssueComment>> {
    let pin = tx
        .try_table::<PinnedComments>()?
        .children(issue_id)
        .next()?;
    tx.table::<IssueComments>().get(pin.comment_id).cloned()
}

fn may_pin(who: &Who) -> Result<(), ApiError> {
    if who.can(RepoRole::Write) {
        Ok(())
    } else {
        Err(ApiError::forbidden("Must have push access to repository"))
    }
}

fn pin_event(
    tx: &mut TxMut<'_>,
    repo: &Repo,
    issue: &Issue,
    comment: &IssueComment,
    action: &'static str,
    sender: i64,
) -> Result<(), ApiError> {
    let urls = payload_urls(tx);
    let full = full_name(tx, repo);
    let mut p = Map::new();
    p.insert(
        "issue".to_owned(),
        to_value(&issue_view(tx, &urls, repo, &full, issue))?,
    );
    p.insert(
        "comment".to_owned(),
        to_value(&comment_view(tx, &urls, repo, &full, issue, comment))?,
    );
    emit(tx, "issue_comment", action, repo, sender, p);
    Ok(())
}

/// Pins a comment of an issue, in place of the comment pinned there before, which sends
/// `issue_comment` `unpinned` first. A comment that is pinned already changes nothing.
pub(crate) fn pin(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let id = ctx.param_i64("comment_id")?;
    let who = who(ctx, &repo)?;
    let urls = ctx.urls().clone();
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let (comment, issue) = comment_and_issue(tx, &repo, id)?;
    may_pin(&who)?;
    if issue.pull.is_some() {
        return Err(ApiError::unprocessable(
            "Comment pinning is not supported on Pull Requests",
        ));
    }
    let before = tx
        .table::<PinnedComments>()
        .children(issue.id)
        .next()
        .cloned();
    if before.as_ref().is_none_or(|p| p.comment_id != comment.id) {
        if let Some(old) = before {
            tx.table_mut::<PinnedComments>().remove(old.comment_id);
            if let Some(old) = tx.table::<IssueComments>().get(old.comment_id).cloned() {
                pin_event(tx, &repo, &issue, &old, "unpinned", who.account.id)?;
            }
        }
        tx.table_mut::<PinnedComments>().insert(PinnedComment {
            comment_id: comment.id,
            repo_id: repo.id,
            issue_id: issue.id,
            pinned_by: who.account.id,
            pinned_at: now,
        })?;
        pin_event(tx, &repo, &issue, &comment, "pinned", who.account.id)?;
    }
    Reply::json(&comment_view(
        tx,
        &urls,
        &repo,
        &full_name(tx, &repo),
        &issue,
        &comment,
    ))
}

/// Unpins a comment; a comment that is not pinned answers `204` as well and sends nothing.
pub(crate) fn unpin(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let id = ctx.param_i64("comment_id")?;
    let who = who(ctx, &repo)?;
    let tx = ctx.tx_mut()?;
    let (comment, issue) = comment_and_issue(tx, &repo, id)?;
    may_pin(&who)?;
    if tx
        .table_mut::<PinnedComments>()
        .remove(comment.id)
        .is_some()
    {
        pin_event(tx, &repo, &issue, &comment, "unpinned", who.account.id)?;
    }
    Ok(Reply::empty())
}

/// Drops the pin of a deleted comment.
pub(crate) fn drop_pin(tx: &mut TxMut<'_>, comment_id: i64) {
    tx.table_mut::<PinnedComments>().remove(comment_id);
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    let Deleted::Repo(repo) = deleted else {
        return Ok(());
    };
    tx.table_mut::<PinnedComments>().remove_in_repo(repo.id);
    Ok(())
}
