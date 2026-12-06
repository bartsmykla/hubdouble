use std::sync::Arc;

use hubdouble_auth::Actor;
use hubdouble_model::{ApiError, Issue, Pull, Repo, Review, ReviewComment, SubjectType, Timestamp};
use hubdouble_render::{ReactionRollup, ReviewCommentLinks, SimpleUser, Team, Urls, escape};
use hubdouble_rest::Ctx;
use hubdouble_store::{Accounts, Issues, Reactions, Teams, Tx};
use serde::Serialize;
use serde_json::Value;

pub fn pull(ctx: &Ctx<'_>) -> Result<Arc<Issue>, ApiError> {
    ctx.tx()
        .table::<Issues>()
        .by_number(ctx.repo()?.id, ctx.param_i64("pull_number")?)
        .filter(|issue| issue.pull.is_some())
        .cloned()
        .ok_or_else(ApiError::not_found)
}

pub fn pull_fields(issue: &Issue) -> Result<&Pull, ApiError> {
    issue.pull.as_ref().ok_or_else(ApiError::not_found)
}

pub fn author(actor: &Actor) -> Result<i64, ApiError> {
    actor
        .account()
        .map(|a| a.id)
        .ok_or_else(ApiError::unauthorized)
}

pub fn app(actor: &Actor) -> Option<i64> {
    match actor {
        Actor::Installation { app, .. } => Some(app.id),
        _ => None,
    }
}

pub struct View<'a> {
    pub tx: &'a Tx,
    pub urls: &'a Urls,
    pub repo: &'a Repo,
    pub name: String,
}

impl<'a> View<'a> {
    pub fn new(tx: &'a Tx, urls: &'a Urls, repo: &'a Repo) -> Result<Self, ApiError> {
        let owner = tx
            .table::<Accounts>()
            .get(repo.owner_id)
            .ok_or_else(ApiError::not_found)?;
        Ok(Self {
            tx,
            urls,
            repo,
            name: format!("{}/{}", escape(&owner.login), escape(&repo.name)),
        })
    }

    pub fn user(&self, id: i64) -> Option<SimpleUser> {
        self.tx
            .table::<Accounts>()
            .get(id)
            .map(|user| SimpleUser::new(self.urls, user))
    }

    pub fn author(&self, id: i64) -> SimpleUser {
        SimpleUser::new(self.urls, self.tx.table::<Accounts>().author(id))
    }

    pub fn full_team(&self, id: i64) -> Option<Team> {
        let teams = self.tx.table::<Teams>();
        let team = teams.get(id)?;
        let org = self.tx.table::<Accounts>().get(team.org_id)?;
        let parent = team.parent_id.and_then(|id| teams.get(id)).map(Arc::as_ref);
        Some(Team::new(self.urls, team, org, parent))
    }

    pub fn review(&self, review: &Review, number: i64) -> hubdouble_render::Review {
        let mut view = hubdouble_render::Review::new(
            self.urls,
            review,
            &self.name,
            number,
            Some(self.author(review.user_id)),
        );
        view.author_association =
            hubdouble_api_pulls::association(self.tx, self.repo, review.user_id);
        view
    }

    pub fn comment(&self, comment: &ReviewComment, number: i64) -> hubdouble_render::ReviewComment {
        let mut view = hubdouble_render::ReviewComment::new(
            self.urls,
            comment,
            &self.name,
            number,
            Some(self.author(comment.user_id)),
        );
        view.author_association =
            hubdouble_api_pulls::association(self.tx, self.repo, comment.user_id);
        if view.subject_type == SubjectType::Line.as_str() && view.line.is_none() {
            view.position = Some(1);
            view.commit_id = self
                .tx
                .table::<crate::anchors::OutdatedAt>()
                .get(comment.thread_id)
                .map_or_else(
                    || comment.original_commit_id.clone(),
                    |o| o.commit.to_string(),
                );
        }
        let mut reactions = self.tx.table::<Reactions>().children(comment.id);
        if let Some(first) = reactions.next() {
            view.reactions = ReactionRollup::new(
                format!("{}/reactions", view.url),
                std::iter::once(first).chain(reactions).map(Arc::as_ref),
            );
        }
        view
    }
}

/// A review comment as `pulls/list-comments-for-review` writes it: GitHub leaves out the line,
/// side and subject fields that the other review comment answers carry, gives an outdated line
/// comment `position` 1 and the commit it had when it became outdated, and marks every comment
/// as not made by Copilot code review, which hubdouble does not have.
#[derive(Serialize)]
pub struct ReviewCommentOfReview {
    pub url: String,
    pub pull_request_review_id: Option<i64>,
    pub id: i64,
    pub node_id: String,
    pub diff_hunk: String,
    pub path: String,
    pub position: Option<i64>,
    pub original_position: Option<i64>,
    pub commit_id: String,
    pub original_commit_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_reply_to_id: Option<i64>,
    pub user: Option<SimpleUser>,
    pub body: String,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub html_url: String,
    pub pull_request_url: String,
    pub author_association: &'static str,
    #[serde(rename = "_links")]
    pub links: ReviewCommentLinks,
    pub reactions: ReactionRollup,
    pub is_copilot_code_review: bool,
    pub copilot_code_review_sources: [Value; 0],
    pub copilot_code_review_severity: Option<&'static str>,
}

impl ReviewCommentOfReview {
    /// `c` is the answer of [`View::comment`]; `outdated_at` is the head before the push that
    /// outdated the comment's thread, a line or a file thread.
    pub fn new(c: hubdouble_render::ReviewComment, outdated_at: Option<&str>) -> Self {
        Self {
            url: c.url,
            pull_request_review_id: c.pull_request_review_id,
            id: c.id,
            node_id: c.node_id,
            diff_hunk: c.diff_hunk,
            path: c.path,
            position: c.position,
            original_position: c.original_position,
            commit_id: outdated_at.map_or(c.commit_id, str::to_owned),
            original_commit_id: c.original_commit_id,
            in_reply_to_id: c.in_reply_to_id,
            user: c.user,
            body: c.body,
            created_at: c.created_at,
            updated_at: c.updated_at,
            html_url: c.html_url,
            pull_request_url: c.pull_request_url,
            author_association: c.author_association,
            links: c.links,
            reactions: c.reactions,
            is_copilot_code_review: false,
            copilot_code_review_sources: [],
            copilot_code_review_severity: None,
        }
    }
}

pub fn rest_view<'a>(ctx: &'a Ctx<'_>) -> Result<View<'a>, ApiError> {
    View::new(ctx.tx(), ctx.urls(), ctx.repo()?)
}
