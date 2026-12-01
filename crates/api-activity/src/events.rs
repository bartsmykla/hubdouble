use std::borrow::Cow;
use std::collections::{BTreeSet, BinaryHeap};
use std::sync::Arc;

use http::HeaderName;
use hubdouble_auth::{Actor, Target, authorize, repo_role};
use hubdouble_model::{Account, AccountKind, ApiError, Repo, RepoRole, Timestamp, Visibility};
use hubdouble_render::{SimpleUser, Urls};
use hubdouble_rest::{Ctx, PageLimit, Reply};
use hubdouble_store::{Accounts, ActivityEvent, ActivityEvents, Repos, Tx};
use serde::Serialize;
use serde_json::Value;

use crate::REPO_METADATA;

const EVENTS: PageLimit = PageLimit {
    results: 300,
    lookahead: 0,
    message: "In order to keep the API fast for everyone, pagination is limited for this resource.",
    documentation_url: "https://docs.github.com/v3/#pagination",
    before_overflow: true,
};

const POLL_INTERVAL: HeaderName = HeaderName::from_static("x-poll-interval");
const PUBLIC_PER_PAGE: usize = 15;
const PER_PAGE: usize = 30;
const MOST_PER_PAGE: usize = 100;

#[derive(Serialize)]
struct EventActor {
    id: i64,
    login: String,
    display_login: String,
    gravatar_id: &'static str,
    url: String,
    avatar_url: String,
}

impl EventActor {
    fn new(urls: &Urls, a: &Account) -> EventActor {
        let segment = if a.kind == AccountKind::Organization {
            "orgs"
        } else {
            "users"
        };
        EventActor {
            id: a.id,
            login: a.login.clone(),
            display_login: display_login(&a.login).to_owned(),
            gravatar_id: "",
            url: format!("{}/{segment}/{}", urls.api, a.login),
            avatar_url: format!("{}/avatars/u/{}?", urls.base, a.id),
        }
    }
}

fn display_login(login: &str) -> &str {
    login.strip_suffix("[bot]").unwrap_or(login)
}

#[derive(Serialize)]
struct EventRepo<'a> {
    id: i64,
    name: &'a str,
    url: String,
}

#[derive(Serialize)]
struct EventView<'a> {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    actor: EventActor,
    repo: EventRepo<'a>,
    payload: Cow<'a, Value>,
    public: bool,
    created_at: Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    org: Option<EventActor>,
}

const HEAD_REPO: &str = "/pull_request/head/repo";

fn view<'a>(
    tx: &Tx,
    (viewer, urls): (&Actor, &Urls),
    (e, actor): &(&'a ActivityEvent, &Account),
) -> EventView<'a> {
    let accounts = tx.table::<Accounts>();
    let deleted = names_deleted(accounts, &e.payload);
    let hidden = hides_head(tx, viewer, e);
    EventView {
        id: e.id.to_string(),
        kind: e.kind,
        actor: EventActor::new(urls, actor),
        repo: EventRepo {
            id: e.repo_id,
            name: &e.repo_name,
            url: format!("{}/repos/{}", urls.api, e.repo_name),
        },
        payload: if deleted || hidden {
            let mut payload = e.payload.clone();
            if deleted {
                ghost_deleted(accounts, &ghost_user(urls), &mut payload);
            }
            if let Some(repo) = payload.pointer_mut(HEAD_REPO).filter(|_| hidden) {
                *repo = Value::Null;
            }
            Cow::Owned(payload)
        } else {
            Cow::Borrowed(&e.payload)
        },
        public: e.public,
        created_at: e.created_at,
        org: e
            .org_id
            .and_then(|id| accounts.get(id))
            .map(|o| EventActor::new(urls, o)),
    }
}

fn hides_head(tx: &Tx, viewer: &Actor, e: &ActivityEvent) -> bool {
    e.payload
        .pointer(HEAD_REPO)
        .and_then(|repo| repo.get("id"))
        .and_then(Value::as_i64)
        .is_some_and(|id| {
            id != e.repo_id
                && tx.table::<Repos>().get(id).is_none_or(|repo| {
                    !hubdouble_auth::can_see(tx, viewer, repo)
                        || hubdouble_auth::require_sso(tx, viewer, repo).is_err()
                })
        })
}

fn account_id(v: &Value) -> Option<i64> {
    let kind = v.get("type")?.as_str()?;
    v.get("login")?.as_str()?;
    matches!(kind, "User" | "Bot" | "Organization")
        .then(|| v.get("id")?.as_i64())
        .flatten()
}

fn names_deleted(accounts: &Accounts, v: &Value) -> bool {
    match v {
        Value::Object(map) => {
            account_id(v).is_some_and(|id| accounts.get(id).is_none())
                || map.values().any(|child| names_deleted(accounts, child))
        }
        Value::Array(items) => items.iter().any(|child| names_deleted(accounts, child)),
        _ => false,
    }
}

fn ghost_deleted(accounts: &Accounts, ghost: &Value, v: &mut Value) {
    if account_id(v).is_some_and(|id| accounts.get(id).is_none()) {
        ghost.clone_into(v);
        return;
    }
    match v {
        Value::Object(map) => map
            .values_mut()
            .for_each(|child| ghost_deleted(accounts, ghost, child)),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|child| ghost_deleted(accounts, ghost, child)),
        _ => {}
    }
}

fn ghost_user(urls: &Urls) -> Value {
    serde_json::to_value(SimpleUser::new(urls, &Account::ghost())).unwrap_or_default()
}

fn reply<'e, S>(
    ctx: &Ctx<'_>,
    per_page: usize,
    newest_first: impl IntoIterator<Item = S>,
) -> Result<Reply, ApiError>
where
    S: Iterator<Item = &'e Arc<ActivityEvent>>,
{
    let oldest = ctx.now().plus_seconds(-ActivityEvent::RETENTION_SECONDS);
    let tx = ctx.tx();
    let accounts = tx.table::<Accounts>();
    let mut streams: Vec<_> = newest_first
        .into_iter()
        .map(|events| {
            events
                .take_while(move |e| e.newest_so_far >= oldest)
                .filter(move |e| e.created_at >= oldest)
                .peekable()
        })
        .collect();
    let mut heads: BinaryHeap<(i64, usize)> = streams
        .iter_mut()
        .enumerate()
        .filter_map(|(at, events)| Some((events.peek()?.id, at)))
        .collect();
    let mut kept: Vec<(&ActivityEvent, &Account)> = Vec::new();
    while kept.len() < EVENTS.results
        && let Some((_, at)) = heads.pop()
        && let Some(events) = streams.get_mut(at)
        && let Some(e) = events.next()
    {
        kept.push((e.as_ref(), accounts.author(e.actor_id).as_ref()));
        if kept.len() < EVENTS.results
            && let Some(next) = events.peek()
        {
            heads.push((next.id, at));
        }
    }
    let shown_to = (ctx.actor(), ctx.urls());
    ctx.page_within_sized(&EVENTS, per_page, MOST_PER_PAGE, &kept, |e| {
        view(tx, shown_to, e)
    })?
    .header(POLL_INTERVAL, "60")
}

fn person<'t>(tx: &'t Tx, login: &str) -> Result<&'t Arc<Account>, ApiError> {
    tx.table::<Accounts>()
        .by_login(login)
        .filter(|a| a.kind != AccountKind::Organization)
        .ok_or_else(ApiError::not_found)
}

fn organization<'t>(tx: &'t Tx, login: &str) -> Result<&'t Arc<Account>, ApiError> {
    tx.table::<Accounts>()
        .by_login(login)
        .filter(|a| a.kind == AccountKind::Organization)
        .ok_or_else(ApiError::not_found)
}

fn is_user(actor: &Actor, user: &Account) -> bool {
    matches!(actor, Actor::User { user: u, .. } if u.id == user.id)
}

fn reaches_private(ctx: &Ctx<'_>, repo: &Arc<Repo>) -> bool {
    let tx = ctx.tx();
    if repo.is_private() {
        return authorize(tx, ctx.actor(), &REPO_METADATA, Target::Repo(repo)).is_ok();
    }
    let private = Arc::new(Repo {
        visibility: Visibility::Private,
        ..Repo::clone(repo)
    });
    authorize(tx, ctx.actor(), &REPO_METADATA, Target::Repo(&private)).is_ok()
}

fn shown(ctx: &Ctx<'_>, e: &ActivityEvent, own: bool) -> bool {
    match ctx.tx().table::<Repos>().get(e.repo_id) {
        Some(repo) => (e.public && !repo.is_private()) || (own && reaches_private(ctx, repo)),
        None => e.public,
    }
}

pub(crate) fn public(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let events = ctx
        .tx()
        .table::<ActivityEvents>()
        .iter()
        .rev()
        .filter(|e| shown(ctx, e, false));
    reply(ctx, PUBLIC_PER_PAGE, [events])
}

pub(crate) fn network(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let repo = ctx.repo()?;
    if repo.is_private() {
        authorize(tx, ctx.actor(), &REPO_METADATA, Target::Repo(repo))?;
    }
    let repos = tx.table::<Repos>();
    let members = repos.network_below(repos.root(repo.id));
    let rows = tx.table::<ActivityEvents>();
    let events = members
        .iter()
        .map(|id| rows.in_repo(*id).rev().filter(|e| shown(ctx, e, false)));
    reply(ctx, PER_PAGE, events)
}

pub(crate) fn org(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let org = organization(tx, ctx.param("org")?)?.id;
    let events = tx
        .table::<ActivityEvents>()
        .iter()
        .rev()
        .filter(|e| e.org_id == Some(org) && shown(ctx, e, false));
    reply(ctx, PER_PAGE, [events])
}

pub(crate) fn repo(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let all = reaches_private(ctx, repo);
    let events = ctx
        .tx()
        .table::<ActivityEvents>()
        .in_repo(repo.id)
        .rev()
        .filter(|e| all || e.public);
    reply(ctx, PER_PAGE, [events])
}

fn by_user(ctx: &Ctx<'_>, only_public: bool) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let user = person(tx, ctx.param("username")?)?;
    let own = !only_public && is_user(ctx.actor(), user);
    let events = tx
        .table::<ActivityEvents>()
        .children(user.id)
        .rev()
        .filter(|e| shown(ctx, e, own));
    reply(ctx, PER_PAGE, [events])
}

pub(crate) fn user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    by_user(ctx, false)
}

pub(crate) fn user_public(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    by_user(ctx, true)
}

pub(crate) fn user_org(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let user = person(tx, ctx.param("username")?)?;
    if !is_user(ctx.actor(), user) {
        return Err(ApiError::not_found());
    }
    let org = organization(tx, ctx.param("org")?)?.id;
    let events = tx
        .table::<ActivityEvents>()
        .iter()
        .rev()
        .filter(|e| e.org_id == Some(org) && shown(ctx, e, true));
    reply(ctx, PER_PAGE, [events])
}

fn received_by(ctx: &Ctx<'_>, only_public: bool) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let user = person(tx, ctx.param("username")?)?;
    let own = !only_public && is_user(ctx.actor(), user);
    let watched: BTreeSet<i64> = tx
        .table::<Repos>()
        .iter()
        .filter(|r| repo_role(tx, user.id, r) >= Some(RepoRole::Write))
        .map(|r| r.id)
        .collect();
    let rows = tx.table::<ActivityEvents>();
    let events = watched.iter().map(|id| {
        rows.in_repo(*id)
            .rev()
            .filter(|e| e.actor_id != user.id && shown(ctx, e, own))
    });
    reply(ctx, PER_PAGE, events)
}

pub(crate) fn received(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    received_by(ctx, false)
}

pub(crate) fn received_public(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    received_by(ctx, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bot_actor_shows_its_login_without_the_bot_suffix() {
        assert_eq!(display_login("renovate[bot]"), "renovate");
        assert_eq!(display_login("octocat"), "octocat");
    }
}
