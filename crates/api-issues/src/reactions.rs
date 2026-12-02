use std::sync::Arc;

use http::StatusCode;
use hubdouble_model::{ApiError, Reaction, ReactionContent, ReactionSubjectKind, Repo, node_id};
use hubdouble_render as r;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Issues, Reactions, Tx};
use serde::Deserialize;

use crate::comments::comment_and_issue;
use crate::shared::{author, invalid, who};

#[derive(Clone, Copy)]
struct Subject {
    kind: ReactionSubjectKind,
    id: i64,
    locked: bool,
}

impl Subject {
    fn refuse_locked(self) -> Result<(), ApiError> {
        if self.locked {
            Err(
                ApiError::forbidden("Unable to react because issue is locked.")
                    .with_docs("https://docs.github.com/articles/locking-conversations/"),
            )
        } else {
            Ok(())
        }
    }
}

fn subject(
    ctx: &Ctx<'_>,
    tx: &Tx,
    repo: &Repo,
    kind: ReactionSubjectKind,
) -> Result<Subject, ApiError> {
    let (id, locked) = if kind == ReactionSubjectKind::Issue {
        let issue = tx
            .table::<Issues>()
            .by_number(repo.id, ctx.param_i64("issue_number")?)
            .ok_or_else(ApiError::not_found)?;
        (issue.id, issue.locked)
    } else {
        let (comment, issue) = comment_and_issue(tx, repo, ctx.param_i64("comment_id")?)?;
        (comment.id, issue.locked)
    };
    Ok(Subject { kind, id, locked })
}

fn of(tx: &Tx, s: Subject) -> impl Iterator<Item = &Arc<Reaction>> {
    tx.table::<Reactions>()
        .children(s.id)
        .filter(move |r| r.subject_kind == s.kind)
}

fn content(text: Option<&str>) -> Result<Option<ReactionContent>, ApiError> {
    text.map(|t| {
        ReactionContent::from_rest(t).ok_or_else(|| invalid("Reaction", "content", "invalid"))
    })
    .transpose()
}

fn list(ctx: &mut Ctx<'_>, kind: ReactionSubjectKind) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let wanted = ctx
        .query()
        .get("content")
        .and_then(ReactionContent::from_rest);
    let tx = ctx.tx();
    let s = subject(ctx, tx, &repo, kind)?;
    let reactions: Vec<&Arc<Reaction>> = of(tx, s)
        .filter(|r| wanted.is_none_or(|w| r.content == w))
        .collect();
    let urls = ctx.urls();
    ctx.page(&reactions, |r| {
        r::Reaction::new(r, Some(author(tx, urls, r.user_id)))
    })
}

#[derive(Deserialize)]
struct NewReaction {
    content: Option<String>,
}

fn create(ctx: &mut Ctx<'_>, kind: ReactionSubjectKind) -> Result<Reply, ApiError> {
    let input: NewReaction = ctx.body()?;
    let wanted = content(input.content.as_deref())?
        .ok_or_else(|| invalid("Reaction", "content", "missing_field"))?;
    let repo = ctx.repo()?.clone();
    let who = who(ctx, &repo)?;
    let s = subject(ctx, ctx.tx(), &repo, kind)?;
    s.refuse_locked()?;
    let urls = ctx.urls().clone();
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let existing = of(tx, s)
        .find(|r| r.user_id == who.account.id && r.content == wanted)
        .cloned();
    let (reaction, status) = if let Some(r) = existing {
        (r, StatusCode::OK)
    } else {
        let rid = tx.next_id();
        let reaction = tx.table_mut::<Reactions>().insert(Reaction {
            id: rid,
            node_id: node_id::entity(node_id::REACTION, rid),
            repo_id: repo.id,
            subject_kind: s.kind,
            subject_id: s.id,
            user_id: who.account.id,
            content: wanted,
            created_at: now,
        })?;
        (reaction, StatusCode::CREATED)
    };
    let view = r::Reaction::new(&reaction, Some(author(tx, &urls, reaction.user_id)));
    Ok(Reply::json(&view)?.status(status))
}

fn delete(ctx: &mut Ctx<'_>, kind: ReactionSubjectKind) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let who = who(ctx, &repo)?;
    let s = subject(ctx, ctx.tx(), &repo, kind)?;
    s.refuse_locked()?;
    let id = ctx.param_i64("reaction_id")?;
    let tx = ctx.tx_mut()?;
    let reaction = of(tx, s)
        .find(|r| r.id == id)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    if reaction.user_id != who.account.id {
        return Err(ApiError::forbidden(
            "You do not have permission to delete this reaction",
        ));
    }
    tx.table_mut::<Reactions>().remove(reaction.id);
    Ok(Reply::empty())
}

pub(crate) fn list_for_comment(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    list(ctx, ReactionSubjectKind::IssueComment)
}

pub(crate) fn create_for_comment(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    create(ctx, ReactionSubjectKind::IssueComment)
}

pub(crate) fn delete_for_comment(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    delete(ctx, ReactionSubjectKind::IssueComment)
}

pub(crate) fn list_for_issue(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    list(ctx, ReactionSubjectKind::Issue)
}

pub(crate) fn create_for_issue(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    create(ctx, ReactionSubjectKind::Issue)
}

pub(crate) fn delete_for_issue(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    delete(ctx, ReactionSubjectKind::Issue)
}
