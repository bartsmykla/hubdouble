use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use http::{HeaderName, StatusCode};
use hubdouble_auth::Actor;
use hubdouble_model::{ApiError, QueryTime, Repo, Requirement, Scope, Timestamp};
use hubdouble_render::{SimpleUser, Urls};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Repos, Tx};
use serde::ser::SerializeStruct as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value, json};

use crate::SIGNED_IN;
use crate::access::{
    WATCH_SCOPES, absent, classic_scope, naming_scopes, oauth_reaches, scoped, sees, signed_in,
    visible_repo,
};
use crate::inbox::sync;
use crate::threads::{
    Cursors, Following, Latest, MANUAL, Notice, SUBSCRIBED, Subject, Thread, Threads,
};

const POLL_INTERVAL: HeaderName = HeaderName::from_static("x-poll-interval");
const POLL_SECONDS: &str = "60";
const PER_PAGE: usize = 50;
const RETENTION_SECONDS: i64 = 90 * 24 * 60 * 60;
const LIST_DOCS: &str = "https://docs.github.com/rest/activity/notifications#list-notifications-for-the-authenticated-user";
const REPO_LIST_DOCS: &str = "https://docs.github.com/rest/activity/notifications#list-repository-notifications-for-the-authenticated-user";
const MARK_DOCS: &str =
    "https://docs.github.com/rest/activity/notifications#mark-notifications-as-read";
const REPO_MARK_DOCS: &str =
    "https://docs.github.com/rest/activity/notifications#mark-repository-notifications-as-read";
const THREAD_DOCS: &str = "https://docs.github.com/rest/activity/notifications#get-a-thread";
const READ_DOCS: &str = "https://docs.github.com/rest/activity/notifications#mark-a-thread-as-read";
const DONE_DOCS: &str = "https://docs.github.com/rest/activity/notifications#mark-a-thread-as-done";
const SUBSCRIPTION_DOCS: &str = "https://docs.github.com/rest/activity/notifications#get-a-thread-subscription-for-the-authenticated-user";
const SUBSCRIBE_DOCS: &str =
    "https://docs.github.com/rest/activity/notifications#set-a-thread-subscription";
const UNSUBSCRIBE_DOCS: &str =
    "https://docs.github.com/rest/activity/notifications#delete-a-thread-subscription";
const INBOX: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[],
    all_of: &[],
    scopes: &WATCH_SCOPES,
};
const FALSE_VALUES: [&str; 7] = ["0", "f", "F", "false", "FALSE", "off", "OFF"];

const REPOSITORY_LINKS: [(&str, &str); 36] = [
    ("forks_url", "/forks"),
    ("keys_url", "/keys{/key_id}"),
    ("collaborators_url", "/collaborators{/collaborator}"),
    ("teams_url", "/teams"),
    ("hooks_url", "/hooks"),
    ("issue_events_url", "/issues/events{/number}"),
    ("events_url", "/events"),
    ("assignees_url", "/assignees{/user}"),
    ("branches_url", "/branches{/branch}"),
    ("tags_url", "/tags"),
    ("blobs_url", "/git/blobs{/sha}"),
    ("git_tags_url", "/git/tags{/sha}"),
    ("git_refs_url", "/git/refs{/sha}"),
    ("trees_url", "/git/trees{/sha}"),
    ("statuses_url", "/statuses/{sha}"),
    ("languages_url", "/languages"),
    ("stargazers_url", "/stargazers"),
    ("contributors_url", "/contributors"),
    ("subscribers_url", "/subscribers"),
    ("subscription_url", "/subscription"),
    ("commits_url", "/commits{/sha}"),
    ("git_commits_url", "/git/commits{/sha}"),
    ("comments_url", "/comments{/number}"),
    ("issue_comment_url", "/issues/comments{/number}"),
    ("contents_url", "/contents/{+path}"),
    ("compare_url", "/compare/{base}...{head}"),
    ("merges_url", "/merges"),
    ("archive_url", "/{archive_format}{/ref}"),
    ("downloads_url", "/downloads"),
    ("issues_url", "/issues{/number}"),
    ("pulls_url", "/pulls{/number}"),
    ("milestones_url", "/milestones{/number}"),
    (
        "notifications_url",
        "/notifications{?since,all,participating}",
    ),
    ("labels_url", "/labels{/name}"),
    ("releases_url", "/releases{/id}"),
    ("deployments_url", "/deployments"),
];

pub(crate) fn register(rest: &mut Registry) {
    rest.handle_writing(
        "activity/list-notifications-for-authenticated-user",
        INBOX,
        |ctx| settled(ctx, list),
    );
    rest.handle_writing(
        "activity/list-repo-notifications-for-authenticated-user",
        SIGNED_IN,
        |ctx| settled(ctx, list_in_repo),
    );
    rest.handle("activity/mark-notifications-as-read", INBOX, |ctx| {
        settled(ctx, mark)
    });
    rest.handle(
        "activity/mark-repo-notifications-as-read",
        SIGNED_IN,
        |ctx| settled(ctx, mark_in_repo),
    );
    rest.handle_writing("activity/get-thread", INBOX, |ctx| settled(ctx, get));
    rest.handle("activity/mark-thread-as-read", INBOX, |ctx| {
        settled(ctx, read)
    });
    rest.handle("activity/mark-thread-as-done", INBOX, |ctx| {
        settled(ctx, done)
    });
    rest.handle_writing(
        "activity/get-thread-subscription-for-authenticated-user",
        INBOX,
        |ctx| settled(ctx, subscription),
    );
    rest.handle("activity/set-thread-subscription", INBOX, |ctx| {
        settled(ctx, subscribe)
    });
    rest.handle("activity/delete-thread-subscription", INBOX, |ctx| {
        settled(ctx, unsubscribe)
    });
}

fn taken(ctx: &Ctx<'_>) -> Option<i64> {
    ctx.tx().table::<Cursors>().get(0).map(|c| c.next)
}

fn settled(
    ctx: &mut Ctx<'_>,
    serve: fn(&mut Ctx<'_>) -> Result<Reply, ApiError>,
) -> Result<Reply, ApiError> {
    let before = taken(ctx);
    let refusal = match serve(ctx) {
        Err(e) if (400..500).contains(&e.status) && taken(ctx) != before => e,
        answer => return answer,
    };
    let status = StatusCode::from_u16(refusal.status).unwrap_or(StatusCode::BAD_REQUEST);
    let mut body = json!({
        "message": refusal.message,
        "documentation_url": refusal.documentation_url,
        "status": refusal.status.to_string(),
    });
    if let Some(text) = &refusal.errors_text {
        body["errors"] = json!(text);
    } else if !refusal.errors.is_empty() {
        body["errors"] = json!(refusal.errors);
    }
    let mut reply = Reply::json(&body)?.status(status);
    for (name, value) in &refusal.headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| ApiError::internal(e.to_string()))?;
        reply = reply.header(name, value)?;
    }
    Ok(reply)
}

struct RepositoryView<'t> {
    repo: &'t Repo,
    owner: SimpleUser,
    full_name: String,
    url: String,
    html_url: String,
}

struct Link<'a>(&'a str, &'static str);

impl std::fmt::Display for Link<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)?;
        f.write_str(self.1)
    }
}

impl Serialize for Link<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl Serialize for RepositoryView<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut out = s.serialize_struct("Repository", 10 + REPOSITORY_LINKS.len())?;
        out.serialize_field("id", &self.repo.id)?;
        out.serialize_field("node_id", &self.repo.node_id)?;
        out.serialize_field("name", &self.repo.name)?;
        out.serialize_field("full_name", &self.full_name)?;
        out.serialize_field("private", &self.repo.is_private())?;
        out.serialize_field("owner", &self.owner)?;
        out.serialize_field("html_url", &self.html_url)?;
        out.serialize_field("description", &self.repo.description)?;
        out.serialize_field("fork", &self.repo.fork_of.is_some())?;
        out.serialize_field("url", &self.url)?;
        for (key, tail) in &REPOSITORY_LINKS {
            out.serialize_field(key, &Link(&self.url, tail))?;
        }
        out.end()
    }
}

#[derive(Serialize)]
struct SubjectView<'t> {
    title: &'t str,
    url: Cow<'t, str>,
    latest_comment_url: Cow<'t, str>,
    #[serde(rename = "type")]
    kind: &'t str,
}

#[derive(Serialize)]
struct ThreadView<'t> {
    id: String,
    unread: bool,
    reason: &'static str,
    updated_at: Timestamp,
    last_read_at: Option<Timestamp>,
    subject: SubjectView<'t>,
    repository: RepositoryView<'t>,
    url: String,
    subscription_url: String,
}

#[derive(Serialize)]
struct SubscriptionView {
    subscribed: bool,
    ignored: bool,
    reason: &'static str,
    created_at: Timestamp,
    url: String,
    thread_url: String,
}

type Listed<'t> = (&'t Thread, Notice, &'t Repo);

fn subject<'t>(subject: &'t Subject, latest: Option<Latest>, repo_url: &str) -> SubjectView<'t> {
    match subject {
        Subject::Issue {
            number,
            pull,
            title,
            ..
        } => {
            let (kind, path) = if *pull {
                ("PullRequest", "pulls")
            } else {
                ("Issue", "issues")
            };
            let url = format!("{repo_url}/{path}/{number}");
            let latest_comment_url = match latest {
                Some(Latest::IssueComment(id)) => format!("{repo_url}/issues/comments/{id}"),
                Some(Latest::ReviewComment(id)) => format!("{repo_url}/pulls/comments/{id}"),
                None => url.clone(),
            };
            SubjectView {
                title,
                url: Cow::Owned(url),
                latest_comment_url: Cow::Owned(latest_comment_url),
                kind,
            }
        }
        Subject::Other {
            kind,
            title,
            url,
            latest_comment_url,
        } => SubjectView {
            title,
            url: Cow::Borrowed(url),
            latest_comment_url: Cow::Borrowed(latest_comment_url),
            kind,
        },
    }
}

fn thread_url(urls: &Urls, id: i64) -> String {
    format!("{}/notifications/threads/{id}", urls.api)
}

fn view<'t>(tx: &Tx, urls: &Urls, (thread, notice, repo): Listed<'t>) -> ThreadView<'t> {
    let owner = tx.table::<Accounts>().author(repo.owner_id);
    let full_name = format!("{}/{}", owner.login, repo.name);
    let repo_url = format!("{}/repos/{full_name}", urls.api);
    let url = thread_url(urls, thread.id);
    ThreadView {
        id: thread.id.to_string(),
        unread: notice.unread,
        reason: notice.reason,
        updated_at: notice.updated_at,
        last_read_at: notice.last_read_at,
        subject: subject(&thread.subject, notice.latest, &repo_url),
        repository: RepositoryView {
            repo,
            owner: SimpleUser::new(urls, owner),
            html_url: format!("{}/{full_name}", urls.web),
            full_name,
            url: repo_url,
        },
        subscription_url: format!("{url}/subscription"),
        url,
    }
}

fn subscription_view(urls: &Urls, id: i64, following: Following) -> SubscriptionView {
    let thread_url = thread_url(urls, id);
    SubscriptionView {
        subscribed: !following.ignored,
        ignored: following.ignored,
        reason: following.reason,
        created_at: following.created_at,
        url: format!("{thread_url}/subscription"),
        thread_url,
    }
}

fn polled(ctx: &Ctx<'_>, reply: Reply) -> Result<Reply, ApiError> {
    scoped(
        ctx,
        reply.header(POLL_INTERVAL, POLL_SECONDS)?,
        &WATCH_SCOPES,
    )
}

fn inbox(ctx: &mut Ctx<'_>) -> Result<i64, ApiError> {
    let user = signed_in(ctx)?.id;
    classic_scope(ctx, &WATCH_SCOPES)?;
    sync(ctx.tx_mut()?)?;
    Ok(user)
}

fn repo_inbox(ctx: &mut Ctx<'_>) -> Result<(i64, Arc<Repo>), ApiError> {
    let user = signed_in(ctx)?.id;
    if !oauth_reaches(ctx.actor(), ctx.repo()?) {
        return Err(ApiError::not_found());
    }
    let repo = visible_repo(ctx)?.clone();
    classic_scope(ctx, &WATCH_SCOPES)?;
    sync(ctx.tx_mut()?)?;
    Ok((user, repo))
}

fn flag(ctx: &Ctx<'_>, name: &str) -> Option<bool> {
    ctx.query()
        .get(name)
        .filter(|value| !value.is_empty())
        .map(|value| !FALSE_VALUES.contains(&value))
}

fn before(ctx: &Ctx<'_>, docs: &str) -> Result<Option<QueryTime>, ApiError> {
    ctx.query()
        .get("before")
        .filter(|s| !s.is_empty())
        .map(|s| {
            Timestamp::parse_query(s, ctx.now())
                .ok()
                .filter(|t| t.at.is_datetime())
                .ok_or_else(|| {
                    ApiError::unprocessable(
                        "The before parameter needs to be in ISO 8601 format: YYYY-MM-DDTHH:MM:SSZ",
                    )
                    .with_docs(docs)
                })
        })
        .transpose()
}

fn reaches(tx: &Tx, actor: &Actor, repo: &Repo) -> bool {
    sees(tx, actor, repo) && oauth_reaches(actor, repo)
}

fn kept(notice: &Notice, now: Timestamp) -> bool {
    notice.updated_at >= now.plus_seconds(-RETENTION_SECONDS)
}

fn shown<'t>(ctx: &'t Ctx<'_>, user_id: i64, repo_id: Option<i64>) -> Vec<Listed<'t>> {
    let tx = ctx.tx();
    let actor = ctx.actor();
    let repos = tx.table::<Repos>();
    let now = ctx.now();
    let mut seen: HashMap<i64, Option<&Repo>> = HashMap::new();
    tx.table::<Threads>()
        .children(user_id)
        .filter(|t| repo_id.is_none_or(|id| t.repo_id == id))
        .filter_map(|t| {
            let repo = *seen.entry(t.repo_id).or_insert_with(|| {
                repos
                    .get(t.repo_id)
                    .map(AsRef::as_ref)
                    .filter(|repo| reaches(tx, actor, repo))
            });
            Some((t.as_ref(), t.notice.filter(|n| kept(n, now))?, repo?))
        })
        .collect()
}

fn listed(
    ctx: &Ctx<'_>,
    user_id: i64,
    repo_id: Option<i64>,
    docs: &'static str,
) -> Result<Reply, ApiError> {
    let since = ctx.since(docs)?;
    let before = before(ctx, docs)?;
    let all = flag(ctx, "all").unwrap_or(false);
    let participating = flag(ctx, "participating").unwrap_or(false);
    let is_done = flag(ctx, "is_done");
    let page = ctx.page_params_sized(PER_PAGE, PER_PAGE)?;
    let mut threads: Vec<Listed<'_>> = shown(ctx, user_id, repo_id)
        .into_iter()
        .filter(|(_, n, _)| {
            (all || (n.unread && is_done != Some(true)))
                && (!participating || n.reason != SUBSCRIBED)
                && is_done.is_none_or(|done| n.done == done)
                && since.is_none_or(|since| n.updated_at > since.at)
                && before.is_none_or(|before| !before.admits(n.updated_at))
        })
        .collect();
    threads.sort_unstable_by_key(|(t, n, _)| std::cmp::Reverse((n.updated_at, t.id)));
    let start = (page.page - 1)
        .saturating_mul(page.per_page)
        .min(threads.len());
    let end = start.saturating_add(page.per_page).min(threads.len());
    let tx = ctx.tx();
    let urls = ctx.urls();
    let views: Vec<ThreadView<'_>> = threads
        .get(start..end)
        .unwrap_or_default()
        .iter()
        .map(|listed| view(tx, urls, *listed))
        .collect();
    let mut reply = Reply::json(&views)?;
    if let Some((_, newest, _)) = threads.get(start) {
        reply = reply.header(http::header::LAST_MODIFIED, &newest.updated_at.http_date())?;
    }
    let last = threads.len().div_ceil(page.per_page).max(1);
    if let Some(link) = ctx
        .link_header(page.page, last)
        .filter(|_| !threads.is_empty())
    {
        reply = reply.header(http::header::LINK, &link)?;
    }
    polled(ctx, reply)
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = inbox(ctx)?;
    listed(ctx, user, None, LIST_DOCS).map_err(|e| naming_scopes(ctx, e, &WATCH_SCOPES))
}

fn list_in_repo(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (user, repo) = repo_inbox(ctx)?;
    listed(ctx, user, Some(repo.id), REPO_LIST_DOCS)
        .map_err(|e| naming_scopes(ctx, e, &WATCH_SCOPES))
}

fn timestamp<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

fn boolean<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(d).map(Some)
}

#[derive(Deserialize, Default)]
struct MarkBody {
    #[serde(default, deserialize_with = "timestamp")]
    last_read_at: Option<String>,
    #[serde(default, deserialize_with = "given")]
    read: Option<Value>,
}

fn given<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

pub(crate) fn real_day(text: &str) -> bool {
    let part = |from: usize, to: usize| text.get(from..to).and_then(|n| n.parse::<u32>().ok());
    let (Some(year), Some(month), Some(day)) = (part(0, 4), part(5, 7), part(8, 10)) else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    let zone = text
        .get(19..)
        .map(|rest| rest.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit()));
    let offset = match zone {
        Some("Z" | "z") => true,
        Some(zone) => {
            let hours = zone.get(1..3).and_then(|n| n.parse::<u32>().ok());
            let minutes = zone.get(4..6).and_then(|n| n.parse::<u32>().ok());
            zone.len() == 6 && hours.is_some_and(|h| h <= 23) && minutes.is_some_and(|m| m <= 59)
        }
        None => false,
    };
    let second = part(17, 19).is_some_and(|s| s <= 59);
    offset && second && (1..=days).contains(&day)
}

fn typed<T: for<'de> Deserialize<'de>>(ctx: &Ctx<'_>, docs: &str) -> Result<T, ApiError> {
    let fields: Map<String, Value> = ctx.body()?;
    serde_json::from_value(Value::Object(fields))
        .map_err(|e| ApiError::unprocessable(format!("Invalid request.\n\n{e}")).with_docs(docs))
}

fn marked(
    ctx: &mut Ctx<'_>,
    user_id: i64,
    repo_id: Option<i64>,
    docs: &'static str,
    takes_read: bool,
) -> Result<Reply, ApiError> {
    let body: MarkBody = typed(ctx, docs)?;
    let now = ctx.now();
    let until = body
        .last_read_at
        .map(|text| {
            Timestamp::parse(&text)
                .ok()
                .filter(|at| at.is_datetime() && real_day(&text))
                .ok_or_else(|| {
                    ApiError::unprocessable(
                        "Invalid request.\n\nlast_read_at is not a valid timestamp.",
                    )
                    .with_docs(docs)
                })
        })
        .transpose()?;
    let read = match body.read.filter(|_| takes_read) {
        None => true,
        Some(Value::Bool(read)) => read,
        Some(_) => {
            return Err(
                ApiError::unprocessable("Invalid request.\n\nread is not a boolean.")
                    .with_docs(docs),
            );
        }
    };
    let changed: Vec<Thread> = shown(ctx, user_id, repo_id)
        .into_iter()
        .filter(|(_, n, _)| {
            until.is_none_or(|until| n.updated_at <= until) && n.unread == read && (read || !n.done)
        })
        .map(|(thread, notice, _)| Thread {
            notice: Some(Notice {
                unread: !read,
                last_read_at: if read { Some(now) } else { notice.last_read_at },
                ..notice
            }),
            ..thread.clone()
        })
        .collect();
    let tx = ctx.tx_mut()?;
    for thread in changed {
        tx.table_mut::<Threads>().replace(thread)?;
    }
    scoped(
        ctx,
        Reply::empty().status(StatusCode::RESET_CONTENT),
        &WATCH_SCOPES,
    )
}

fn mark(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = inbox(ctx)?;
    marked(ctx, user, None, MARK_DOCS, true).map_err(|e| naming_scopes(ctx, e, &WATCH_SCOPES))
}

fn mark_in_repo(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (user, repo) = repo_inbox(ctx)?;
    marked(ctx, user, Some(repo.id), REPO_MARK_DOCS, false)
        .map_err(|e| naming_scopes(ctx, e, &WATCH_SCOPES))
}

fn own_thread(ctx: &mut Ctx<'_>, docs: &'static str) -> Result<(Thread, Notice), ApiError> {
    let user = inbox(ctx)?;
    let tx = ctx.tx();
    Some(ctx.param("thread_id")?)
        .map(|id| id.trim().strip_prefix('+').unwrap_or(id.trim()))
        .filter(|id| id.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|id| id.parse::<i64>().ok())
        .and_then(|id| tx.table::<Threads>().get(id))
        .filter(|t| t.user_id == user)
        .filter(|t| {
            tx.table::<Repos>()
                .get(t.repo_id)
                .is_some_and(|repo| reaches(tx, ctx.actor(), repo))
        })
        .and_then(|t| Some((Thread::clone(t), t.notice.filter(|n| kept(n, ctx.now()))?)))
        .ok_or_else(|| absent(ctx, docs, &WATCH_SCOPES))
}

fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (thread, notice) = own_thread(ctx, THREAD_DOCS)?;
    let tx = ctx.tx();
    let repo = tx
        .table::<Repos>()
        .get(thread.repo_id)
        .ok_or_else(|| absent(ctx, THREAD_DOCS, &WATCH_SCOPES))?;
    let shown = Notice {
        last_read_at: None,
        ..notice
    };
    let reply = Reply::json(&view(tx, ctx.urls(), (&thread, shown, repo)))?;
    polled(ctx, reply)
}

fn change(
    ctx: &mut Ctx<'_>,
    thread: Thread,
    notice: Notice,
    status: StatusCode,
) -> Result<Reply, ApiError> {
    ctx.tx_mut()?.table_mut::<Threads>().replace(Thread {
        notice: Some(notice),
        ..thread
    })?;
    scoped(ctx, Reply::empty().status(status), &WATCH_SCOPES)
}

fn read_at(notice: Notice, now: Timestamp) -> Option<Timestamp> {
    if notice.unread {
        Some(now)
    } else {
        notice.last_read_at
    }
}

fn read(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (thread, notice) = own_thread(ctx, READ_DOCS)?;
    let notice = Notice {
        unread: false,
        last_read_at: read_at(notice, ctx.now()),
        ..notice
    };
    change(ctx, thread, notice, StatusCode::RESET_CONTENT)
}

fn done(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (thread, notice) = own_thread(ctx, DONE_DOCS)?;
    let notice = Notice {
        unread: false,
        done: true,
        last_read_at: read_at(notice, ctx.now()),
        ..notice
    };
    change(ctx, thread, notice, StatusCode::NO_CONTENT)
}

fn subscription(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (thread, _) = own_thread(ctx, SUBSCRIPTION_DOCS)?;
    let following = thread
        .following
        .ok_or_else(|| absent(ctx, SUBSCRIPTION_DOCS, &WATCH_SCOPES))?;
    let reply = Reply::json(&subscription_view(ctx.urls(), thread.id, following))?;
    scoped(ctx, reply, &WATCH_SCOPES)
}

#[derive(Deserialize, Default)]
struct SubscribeBody {
    #[serde(default, deserialize_with = "boolean")]
    ignored: Option<bool>,
}

fn subscribe(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (thread, _) = own_thread(ctx, SUBSCRIBE_DOCS)?;
    let body: SubscribeBody =
        typed(ctx, SUBSCRIBE_DOCS).map_err(|e| naming_scopes(ctx, e, &WATCH_SCOPES))?;
    let following = Following {
        reason: thread.following.map_or(MANUAL, |f| f.reason),
        ignored: body.ignored.unwrap_or(false),
        created_at: thread.following.map_or_else(|| ctx.now(), |f| f.created_at),
    };
    let reply = Reply::json(&subscription_view(ctx.urls(), thread.id, following))?;
    ctx.tx_mut()?.table_mut::<Threads>().replace(Thread {
        following: Some(following),
        muted: false,
        ..thread
    })?;
    scoped(ctx, reply, &WATCH_SCOPES)
}

fn unsubscribe(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (thread, _) = own_thread(ctx, UNSUBSCRIBE_DOCS)?;
    ctx.tx_mut()?.table_mut::<Threads>().replace(Thread {
        following: None,
        muted: true,
        ..thread
    })?;
    scoped(ctx, Reply::empty(), &WATCH_SCOPES)
}
