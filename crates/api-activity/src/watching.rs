use std::sync::Arc;

use hubdouble_model::{Access, ApiError, Grant, Repo, Requirement, Scope, Timestamp};
use hubdouble_render::{Repository, SimpleUser, Urls};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Repos};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::access::{
    AppGrant, WATCH_SCOPES, absent, app_grant, classic_scope, collaborators_only, repository,
    scoped, sees, signed_in, visible_repo,
};
use crate::tables::{Subscription, Subscriptions, pair};

const WATCHERS_DOCS: &str = "https://docs.github.com/rest/activity/watching#list-watchers";
const SUBSCRIPTION_DOCS: &str =
    "https://docs.github.com/rest/activity/watching#get-a-repository-subscription";
const WATCHED_BY_USER_DOCS: &str =
    "https://docs.github.com/rest/activity/watching#list-repositories-watched-by-a-user";
const WATCHING: &str = "watching";
const WATCHING_GRANT: AppGrant = AppGrant {
    permission: WATCHING,
    access: Access::Read,
    accepted: "watching=read",
};

const SIGNED_IN: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[],
    all_of: &[],
    scopes: &[],
};

const WATCHING_READ: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[],
    all_of: &[Grant::read(WATCHING)],
    scopes: &[],
};

pub(crate) fn register(rest: &mut Registry) {
    rest.handle(
        "activity/list-watchers-for-repo",
        Requirement::public(),
        list_watchers,
    );
    rest.handle("activity/get-repo-subscription", SIGNED_IN, get);
    rest.handle("activity/set-repo-subscription", SIGNED_IN, set);
    rest.handle("activity/delete-repo-subscription", SIGNED_IN, delete);
    rest.handle(
        "activity/list-watched-repos-for-authenticated-user",
        WATCHING_READ,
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
    let repo = collaborators_only(ctx, WATCHERS_DOCS)?;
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

fn own_subscription<'c>(ctx: &'c Ctx<'_>) -> Result<(i64, &'c Arc<Repo>), ApiError> {
    let user = signed_in(ctx)?.id;
    let repo = visible_repo(ctx)?;
    classic_scope(ctx, &WATCH_SCOPES)?;
    Ok((user, repo))
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (user, repo) = own_subscription(ctx)?;
    let subscription = ctx
        .tx()
        .table::<Subscriptions>()
        .by_key(&pair(repo.id, user))
        .ok_or_else(|| absent(ctx, SUBSCRIPTION_DOCS, &WATCH_SCOPES))?;
    scoped(
        ctx,
        Reply::json(&view(ctx, repo, subscription))?,
        &WATCH_SCOPES,
    )
}

fn boolean<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(d).map(Some)
}

#[derive(Deserialize, Default)]
struct SubscriptionBody {
    #[serde(default, rename = "subscribed", deserialize_with = "boolean")]
    _subscribed: Option<bool>,
    #[serde(default, deserialize_with = "boolean")]
    ignored: Option<bool>,
}

pub(crate) fn set(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (user_id, repo) = own_subscription(ctx)?;
    let repo = repo.clone();
    let fields: Map<String, Value> = ctx.body()?;
    let body: SubscriptionBody = serde_json::from_value(Value::Object(fields))
        .map_err(|e| ApiError::unprocessable(format!("Invalid request.\n\n{e}")))?;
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
    scoped(
        ctx,
        Reply::json(&view(ctx, &repo, &subscription))?,
        &WATCH_SCOPES,
    )
}

pub(crate) fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (user, repo) = own_subscription(ctx)?;
    let repo = repo.id;
    let subscription = ctx
        .tx()
        .table::<Subscriptions>()
        .by_key(&pair(repo, user))
        .map(|s| s.id);
    if let Some(id) = subscription {
        ctx.tx_mut()?.table_mut::<Subscriptions>().remove(id);
    }
    scoped(ctx, Reply::empty(), &WATCH_SCOPES)
}

pub(crate) fn watched_by_me(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = signed_in(ctx)?.id;
    app_grant(ctx, &WATCHING_GRANT)?;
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
    crate::events::account(ctx.tx(), ctx.param("username")?, WATCHED_BY_USER_DOCS)?;
    ctx.page(&[], Repository::clone)
}
