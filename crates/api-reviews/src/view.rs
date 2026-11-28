use std::sync::Arc;

use hubdouble_auth::Actor;
use hubdouble_model::{ApiError, Issue, Pull, Repo, Review, ReviewComment};
use hubdouble_render::{ReactionRollup, SimpleUser, Team, Urls, escape};
use hubdouble_rest::Ctx;
use hubdouble_store::{Accounts, Issues, Reactions, Teams, Tx};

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

pub fn rest_view<'a>(ctx: &'a Ctx<'_>) -> Result<View<'a>, ApiError> {
    View::new(ctx.tx(), ctx.urls(), ctx.repo()?)
}
