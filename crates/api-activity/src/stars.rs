use std::collections::HashMap;
use std::sync::Arc;

use hubdouble_model::{
    Access, ApiError, Event, Grant, Repo, Requirement, Scope, Timestamp, civil_from_days,
};
use hubdouble_render::{Repository, SimpleUser, Urls};
use hubdouble_rest::{Ctx, GithubMedia, PageLimit, Registry, Reply, Vnd, accept_header};
use hubdouble_store::{Accounts, Repos, TxMut};
use serde::Serialize;
use serde_json::{Map, Value, json};

use hubdouble_auth::Actor;

use crate::access::{
    AppGrant, PRIVATE_STAR_SCOPES, STAR_SCOPES, absent, account_id, app_grant, app_grant_on,
    classic_scope, collaborators_only, repository, scoped, sees, signed_in, stargazers,
    visible_repo,
};
use crate::tables::{Star, Stars, pair};
use crate::{REPO_METADATA, SIGNED_IN};

const STARRING: &str = "starring";
const LIST_GRANT: AppGrant = AppGrant {
    permission: STARRING,
    access: Access::Read,
    accepted: "starring=read",
};
const CHECK_GRANT: AppGrant = AppGrant {
    permission: STARRING,
    access: Access::Read,
    accepted: "metadata=read,starring=read",
};
const WRITE_GRANT: AppGrant = AppGrant {
    permission: STARRING,
    access: Access::Write,
    accepted: "metadata=read,starring=write",
};
const DAY: i64 = 24 * 60 * 60;
const WEEK: i64 = 7 * DAY;
const THURSDAY: i64 = 4;
const HOUR: i64 = 60 * 60;
const PACIFIC_STANDARD: i64 = -8 * HOUR;
const HISTORY_PER_PAGE: usize = 30;
const HISTORY_PAGES: usize = 100;
const STARGAZERS_DOCS: &str = "https://docs.github.com/rest/activity/starring#list-stargazers";
const CHECK_DOCS: &str = "https://docs.github.com/rest/activity/starring#check-if-a-repository-is-starred-by-the-authenticated-user";
const STARRED_BY_USER_DOCS: &str =
    "https://docs.github.com/rest/activity/starring#list-repositories-starred-by-a-user";
const HISTORY_DOCS: &str =
    "https://docs.github.com/rest/activity/starring#get-repository-star-history";

const STARRING_READ: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[],
    all_of: &[Grant::read(STARRING)],
    scopes: &[],
};

const STARRING_WRITE: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[],
    all_of: &[Grant::write(STARRING)],
    scopes: &[],
};

pub(crate) fn register(rest: &mut Registry) {
    rest.handle(
        "activity/list-stargazers-for-repo",
        Requirement::public(),
        list_stargazers,
    );
    rest.handle(
        "activity/get-stargazer-count-for-repo",
        REPO_METADATA,
        count,
    );
    rest.handle(
        "activity/get-stargazer-history-for-repo",
        REPO_METADATA,
        history,
    );
    rest.handle(
        "activity/list-repos-starred-by-authenticated-user",
        SIGNED_IN,
        starred_by_me,
    );
    rest.handle(
        "activity/list-repos-starred-by-user",
        Requirement::public(),
        starred_by_user,
    );
    rest.handle(
        "activity/check-repo-is-starred-by-authenticated-user",
        STARRING_READ,
        check,
    );
    rest.handle(
        "activity/star-repo-for-authenticated-user",
        STARRING_WRITE,
        star,
    );
    rest.handle(
        "activity/unstar-repo-for-authenticated-user",
        STARRING_WRITE,
        unstar,
    );
}

const STARGAZERS: PageLimit = PageLimit {
    results: 40_000,
    lookahead: 0,
    message: "In order to keep the API fast for everyone, pagination is limited for this resource.",
    documentation_url: "https://docs.github.com/v3/#pagination",
    before_overflow: true,
};

const STARRED: PageLimit = PageLimit {
    before_overflow: false,
    ..STARGAZERS
};

fn wants_star_times(ctx: &Ctx<'_>) -> bool {
    accept_header(ctx.headers()).is_some_and(|accept| {
        GithubMedia::of(&accept, Vnd::of(ctx.operation_id()))
            .is_some_and(|media| media.params().any(|name| name == "star"))
    })
}

#[derive(Serialize)]
#[serde(untagged)]
enum StargazerView {
    Plain(SimpleUser),
    Timed {
        starred_at: Timestamp,
        user: SimpleUser,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum StarredView {
    Plain(Box<Repository>),
    Timed {
        starred_at: Timestamp,
        repo: Box<Repository>,
    },
}

pub(crate) fn list_stargazers(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = collaborators_only(ctx, STARGAZERS_DOCS)?;
    let tx = ctx.tx();
    let accounts = tx.table::<Accounts>();
    let mut stars: Vec<&Arc<Star>> = tx.table::<Stars>().in_repo(repo.id).collect();
    stars.sort_unstable_by_key(|s| (s.starred_at, s.id));
    let timed = wants_star_times(ctx);
    let urls = ctx.urls();
    ctx.page_within(&STARGAZERS, &stars, |s| {
        let user = SimpleUser::new(urls, accounts.author(s.user_id));
        if timed {
            StargazerView::Timed {
                starred_at: s.starred_at,
                user,
            }
        } else {
            StargazerView::Plain(user)
        }
    })
}

#[derive(Serialize)]
struct Count {
    count: i64,
}

pub(crate) fn count(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    Reply::json(&Count {
        count: stargazers(ctx.tx(), repo.id),
    })
}

#[derive(Serialize)]
struct Week {
    #[serde(rename = "week")]
    start: i64,
    total: u32,
    days: [u32; 7],
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn sunday_from(days: i64) -> i64 {
    days + (7 - (days + THURSDAY).rem_euclid(7)) % 7
}

fn pacific_offset(t: i64) -> i64 {
    let (year, _, _) = civil_from_days(t.div_euclid(DAY));
    let (begin, end) = if year >= 2007 {
        (
            sunday_from(days_from_civil(year, 3, 8)),
            sunday_from(days_from_civil(year, 11, 1)),
        )
    } else {
        (
            sunday_from(days_from_civil(year, 4, 1)),
            sunday_from(days_from_civil(year, 10, 25)),
        )
    };
    let begin = begin.saturating_mul(DAY).saturating_add(10 * HOUR);
    let end = end.saturating_mul(DAY).saturating_add(9 * HOUR);
    if (begin..end).contains(&t) {
        PACIFIC_STANDARD + HOUR
    } else {
        PACIFIC_STANDARD
    }
}

fn place(t: Timestamp) -> (i64, usize) {
    let local = t.unix().saturating_add(pacific_offset(t.unix()));
    let day = local.div_euclid(DAY);
    let week = (day - (day + THURSDAY).rem_euclid(7)).saturating_mul(DAY);
    let weekday = usize::try_from(local.saturating_sub(week) / DAY).unwrap_or_default();
    (week, weekday)
}

fn week_of(t: Timestamp) -> i64 {
    place(t).0
}

pub(crate) fn history(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let page = ctx.page_params_sized(HISTORY_PER_PAGE, HISTORY_PER_PAGE)?;
    if page.page > HISTORY_PAGES {
        return Err(
            ApiError::unprocessable("Pagination is limited to 100 pages.").with_docs(HISTORY_DOCS),
        );
    }
    let newest = week_of(ctx.now());
    let oldest = week_of(repo.created_at).min(newest);
    let weeks = usize::try_from(newest.saturating_sub(oldest) / WEEK + 1).unwrap_or(usize::MAX);
    let mut by_week: HashMap<i64, [u32; 7]> = HashMap::new();
    for star in ctx.tx().table::<Stars>().in_repo(repo.id) {
        let (week, day) = place(star.starred_at);
        if let Some(count) = by_week.entry(week).or_default().get_mut(day) {
            *count += 1;
        }
    }
    let start = (page.page - 1).saturating_mul(page.per_page).min(weeks);
    let end = start.saturating_add(page.per_page).min(weeks);
    let shown: Vec<Week> = (start..end)
        .map(|back| {
            let back = i64::try_from(back).unwrap_or(i64::MAX);
            let start = newest.saturating_sub(back.saturating_mul(WEEK));
            let days = by_week.get(&start).copied().unwrap_or_default();
            Week {
                start,
                total: days.iter().sum(),
                days,
            }
        })
        .collect();
    let reply = Reply::json(&shown)?;
    let last = weeks.div_ceil(page.per_page).clamp(1, HISTORY_PAGES);
    match ctx.link_header(page.page, last) {
        Some(link) => reply.header(http::header::LINK, &link),
        None => Ok(reply),
    }
}

fn starred(ctx: &Ctx<'_>, user_id: i64, private: bool) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let actor = ctx.actor();
    let repos = tx.table::<Repos>();
    let mut rows: Vec<(&Star, &Arc<Repo>)> = tx
        .table::<Stars>()
        .children(user_id)
        .filter_map(|s| Some((s.as_ref(), repos.get(s.repo_id)?)))
        .filter(|(_, r)| (private || !r.is_private()) && sees(tx, actor, r))
        .collect();
    let query = ctx.query();
    let by_push = query.get("sort") == Some("updated");
    let ascending = query.get("direction") == Some("asc");
    rows.sort_unstable_by(|(a, pushed_a), (b, pushed_b)| {
        let order = if by_push {
            let pushed = |r: &Repo| r.pushed_at.unwrap_or(r.created_at);
            pushed(pushed_a).cmp(&pushed(pushed_b))
        } else {
            a.starred_at.cmp(&b.starred_at)
        }
        .then(a.id.cmp(&b.id));
        if ascending { order } else { order.reverse() }
    });
    let timed = wants_star_times(ctx);
    let urls = ctx.urls();
    ctx.page_within(&STARRED, &rows, |(s, r)| {
        let repo = Box::new(repository(tx, urls, actor, r));
        if timed {
            StarredView::Timed {
                starred_at: s.starred_at,
                repo,
            }
        } else {
            StarredView::Plain(repo)
        }
    })
}

pub(crate) fn starred_by_me(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = signed_in(ctx)?.id;
    let private = app_grant(ctx, &LIST_GRANT).is_ok();
    starred(ctx, user, private)
}

pub(crate) fn starred_by_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = account_id(ctx.tx(), ctx.param("username")?, STARRED_BY_USER_DOCS)?;
    let own = matches!(ctx.actor(), Actor::User { user: caller, .. } if caller.id == user);
    let private = own && app_grant(ctx, &LIST_GRANT).is_ok();
    starred(ctx, user, private)
}

fn star_scopes(repo: &Repo) -> &'static [&'static str] {
    if repo.is_private() {
        &PRIVATE_STAR_SCOPES
    } else {
        &STAR_SCOPES
    }
}

fn own_star<'c>(ctx: &'c Ctx<'_>, grant: &AppGrant) -> Result<(i64, &'c Arc<Repo>), ApiError> {
    let user = signed_in(ctx)?.id;
    let repo = visible_repo(ctx)?;
    app_grant_on(ctx, grant, Some(repo))?;
    classic_scope(ctx, star_scopes(repo))?;
    Ok((user, repo))
}

pub(crate) fn check(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (user, repo) = own_star(ctx, &CHECK_GRANT)?;
    if ctx
        .tx()
        .table::<Stars>()
        .by_key(&pair(repo.id, user))
        .is_none()
    {
        return Err(absent(ctx, CHECK_DOCS, star_scopes(repo)));
    }
    scoped(ctx, Reply::empty(), star_scopes(repo))
}

fn announce(
    tx: &mut TxMut<'_>,
    repo: &Repo,
    sender_id: i64,
    (name, action): (&'static str, &'static str),
    starred_at: Option<Value>,
) -> Result<(), ApiError> {
    let urls = Urls::new(tx.config(), "");
    let repository = repository(tx, &urls, &Actor::Anonymous, repo);
    let mut payload = Map::new();
    payload.insert(
        "repository".to_owned(),
        serde_json::to_value(repository).map_err(|e| ApiError::internal(e.to_string()))?,
    );
    if let Some(at) = starred_at {
        payload.insert("starred_at".to_owned(), at);
    }
    hubdouble_hooks::emit(
        tx,
        Event {
            name,
            action: Some(action),
            repo_id: Some(repo.id),
            org_id: None,
            sender_id,
            app_id: None,
            installation_id: None,
            payload,
        },
    );
    Ok(())
}

pub(crate) fn star(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (user_id, repo) = own_star(ctx, &WRITE_GRANT)?;
    let repo = repo.clone();
    if ctx
        .tx()
        .table::<Stars>()
        .by_key(&pair(repo.id, user_id))
        .is_some()
    {
        return scoped(ctx, Reply::empty(), star_scopes(&repo));
    }
    let starred_at = ctx.now();
    let tx = ctx.tx_mut()?;
    let id = tx.next_id();
    tx.table_mut::<Stars>().insert(Star {
        id,
        repo_id: repo.id,
        user_id,
        starred_at,
    })?;
    announce(
        tx,
        &repo,
        user_id,
        ("star", "created"),
        Some(json!(starred_at)),
    )?;
    announce(tx, &repo, user_id, ("watch", "started"), None)?;
    scoped(ctx, Reply::empty(), star_scopes(&repo))
}

pub(crate) fn unstar(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (user_id, repo) = own_star(ctx, &WRITE_GRANT)?;
    let repo = repo.clone();
    let Some(star) = ctx
        .tx()
        .table::<Stars>()
        .by_key(&pair(repo.id, user_id))
        .map(|s| s.id)
    else {
        return scoped(ctx, Reply::empty(), star_scopes(&repo));
    };
    let tx = ctx.tx_mut()?;
    tx.table_mut::<Stars>().remove(star);
    announce(tx, &repo, user_id, ("star", "deleted"), Some(Value::Null))?;
    scoped(ctx, Reply::empty(), star_scopes(&repo))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_star_counts_on_the_day_and_week_that_live_github_gives_it() {
        // Given the stars of 2017-10-11T00:40:42Z and 2026-03-10T07:15:41Z, which live GitHub
        // counted on the Tuesdays of the weeks 1507420800 and 1772928000, and the week 1795910400
        // that it answered on 2026-12-01
        let autumn = Timestamp(1_507_682_442);
        let spring = Timestamp(1_773_126_941);
        let sunday = 1_795_910_400;

        // Then both stars are on those Tuesdays, and a winter week holds the seconds from 08:00
        // UTC of its Sunday to 08:00 UTC of the next Sunday
        assert_eq!(place(autumn), (1_507_420_800, 2));
        assert_eq!(place(spring), (1_772_928_000, 2));
        assert_eq!(week_of(Timestamp(sunday + 8 * 3600)), sunday);
        assert_eq!(week_of(Timestamp(sunday + WEEK + 8 * 3600 - 1)), sunday);
        assert_eq!(week_of(Timestamp(sunday + 8 * 3600 - 1)), sunday - WEEK);
        assert_eq!(place(Timestamp(i64::MIN)).0, i64::MIN);
    }
}
