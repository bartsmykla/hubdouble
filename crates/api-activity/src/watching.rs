use std::sync::Arc;

use hubdouble_model::{ApiError, Repo, Requirement, Scope, Timestamp};
use hubdouble_render::{Repository, SimpleUser, Urls};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Repos};
use serde::{Deserialize, Serialize};

use crate::access::{collaborators_only, repository, sees, signed_in, visible_repo};
use crate::tables::{Subscription, Subscriptions, pair};

const WATCHERS_DOCS: &str = "https://docs.github.com/rest/activity/watching#list-watchers";

const SIGNED_IN: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[],
    all_of: &[],
    scopes: &[],
};

pub(crate) fn register(rest: &mut Registry) {
    rest.handle(
        "activity/list-watchers-for-repo",
        crate::REPO_LISTING,
        list_watchers,
    );
    rest.handle("activity/get-repo-subscription", SIGNED_IN, get);
    rest.handle("activity/set-repo-subscription", SIGNED_IN, set);
    rest.handle("activity/delete-repo-subscription", SIGNED_IN, delete);
    rest.handle(
        "activity/list-watched-repos-for-authenticated-user",
        SIGNED_IN,
        watched_by_me,
    );
    rest.handle(
        "activity/list-repos-watched-by-user",
        Requirement::public(),
        watched_by_user,
    );
}

#[derive(Serialize)]
struct SubscriptionView {
    subscribed: bool,
    ignored: bool,
    reason: Option<&'static str>,
    created_at: Timestamp,
    url: String,
    repository_url: String,
}

fn view(ctx: &Ctx<'_>, repo: &Repo, s: &Subscription) -> SubscriptionView {
    let urls: &Urls = ctx.urls();
    let owner = ctx.tx().table::<Accounts>().author(repo.owner_id);
    let repository_url = format!("{}/repos/{}/{}", urls.api, owner.login, repo.name);
    SubscriptionView {
        subscribed: !s.ignored,
        ignored: s.ignored,
        reason: None,
        created_at: s.created_at,
        url: format!("{repository_url}/subscription"),
        repository_url,
    }
}

pub(crate) fn list_watchers(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    collaborators_only(ctx, repo, WATCHERS_DOCS)?;
    let tx = ctx.tx();
    let accounts = tx.table::<Accounts>();
    let mut watchers: Vec<&Arc<Subscription>> = tx
        .table::<Subscriptions>()
        .in_repo(repo.id)
        .filter(|s| !s.ignored)
        .collect();
    watchers.sort_unstable_by_key(|s| (s.created_at, s.id));
    let urls = ctx.urls();
    ctx.page(&watchers, |s| {
        SimpleUser::new(urls, accounts.author(s.user_id))
    })
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = signed_in(ctx)?.id;
    let repo = visible_repo(ctx)?;
    let subscription = ctx
        .tx()
        .table::<Subscriptions>()
        .by_key(&pair(repo.id, user))
        .ok_or_else(ApiError::not_found)?;
    Reply::json(&view(ctx, repo, subscription))
}

#[derive(Deserialize, Default)]
struct SubscriptionBody {
    ignored: Option<bool>,
}

pub(crate) fn set(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user_id = signed_in(ctx)?.id;
    let repo = visible_repo(ctx)?.clone();
    let body: SubscriptionBody = if ctx.raw_body().is_empty() {
        SubscriptionBody::default()
    } else {
        ctx.body()?
    };
    let before = ctx
        .tx()
        .table::<Subscriptions>()
        .by_key(&pair(repo.id, user_id))
        .cloned();
    let created_at = ctx.now();
    let tx = ctx.tx_mut()?;
    let subscription = Subscription {
        id: match &before {
            Some(s) => s.id,
            None => tx.next_id(),
        },
        repo_id: repo.id,
        user_id,
        ignored: body.ignored.unwrap_or(false),
        created_at: before.map_or(created_at, |s| s.created_at),
    };
    tx.table_mut::<Subscriptions>()
        .replace(subscription.clone())?;
    Reply::json(&view(ctx, &repo, &subscription))
}

pub(crate) fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = signed_in(ctx)?.id;
    let repo = visible_repo(ctx)?.id;
    let subscription = ctx
        .tx()
        .table::<Subscriptions>()
        .by_key(&pair(repo, user))
        .map(|s| s.id);
    if let Some(id) = subscription {
        ctx.tx_mut()?.table_mut::<Subscriptions>().remove(id);
    }
    Ok(Reply::empty())
}

pub(crate) fn watched_by_me(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = signed_in(ctx)?.id;
    let tx = ctx.tx();
    let actor = ctx.actor();
    let repos = tx.table::<Repos>();
    let watched: Vec<&Arc<Repo>> = tx
        .table::<Subscriptions>()
        .children(user)
        .filter(|s| !s.ignored)
        .filter_map(|s| repos.get(s.repo_id))
        .filter(|r| sees(tx, actor, r))
        .collect();
    let urls = ctx.urls();
    ctx.page(&watched, |r| repository(tx, urls, actor, r))
}

pub(crate) fn watched_by_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    crate::events::person(ctx.tx(), ctx.param("username")?)?;
    Reply::json::<[Repository; 0]>(&[])
}
