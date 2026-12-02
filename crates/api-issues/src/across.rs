use std::sync::Arc;

use http::HeaderName;
use hubdouble_api_pulls::{Reviewer, StateEvents, StateKind};
use hubdouble_auth::{Actor, Target, authorize, repo_role};
use hubdouble_model::{
    Access, Account, AccountKind, ApiError, Issue, IssueState, MembershipState, Repo, RepoRole,
    Requirement, Scope, Timestamp, TokenKind,
};
use hubdouble_render as r;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{
    Accounts, Installations, IssueComments, Issues, Labels, Memberships, Repos, Reviews, Tx,
};
use serde::Serialize;

use crate::comments::REPOSITORY_COMMENTS;
use crate::events;
use crate::issues::DEFAULT_TYPES;
use crate::shared::{ISSUES_READ, full_name, invalid_value, issue_view, label_filter};

pub(crate) const SIGNED_IN: Requirement = Requirement {
    any_of: &[],
    all_of: &[],
    scope: Scope::User,
    scopes: &[],
};

const ORGANIZATION: Requirement = Requirement {
    any_of: &[],
    all_of: &[],
    scope: Scope::Org,
    scopes: &[],
};

const FILTER_DOCS: &str = "https://docs.github.com/v3/issues/";
const ALL_DOCS: &str =
    "https://docs.github.com/rest/issues/issues#list-issues-assigned-to-the-authenticated-user";
const USER_DOCS: &str = "https://docs.github.com/rest/issues/issues#list-user-account-issues-assigned-to-the-authenticated-user";
const ORG_DOCS: &str = "https://docs.github.com/rest/issues/issues#list-organization-issues-assigned-to-the-authenticated-user";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    Assigned,
    Created,
    Mentioned,
    Subscribed,
    Everything,
}

impl Filter {
    fn parse(value: Option<&str>) -> Result<Filter, ApiError> {
        match value {
            None | Some("assigned") => Ok(Filter::Assigned),
            Some("created") => Ok(Filter::Created),
            Some("mentioned") => Ok(Filter::Mentioned),
            Some("subscribed") => Ok(Filter::Subscribed),
            Some("repos" | "all") => Ok(Filter::Everything),
            Some(other) => Err(invalid_value("Issue", "filter", other).with_docs(FILTER_DOCS)),
        }
    }

    fn keeps(self, tx: &Tx, user: i64, issue: &Issue) -> bool {
        let assigned = || issue.assignee_ids.contains(&user);
        let created = || issue.user_id == user;
        let recorded = |kind: StateKind| {
            tx.table::<StateEvents>()
                .children(issue.id)
                .any(|e| e.actor_id == user && e.kind == kind)
        };
        let mentioned = || recorded(StateKind::Mentioned);
        let asked = || {
            tx.table::<StateEvents>().children(issue.id).any(|e| {
                matches!(&e.kind, StateKind::ReviewRequested(Reviewer::User(id)) if *id == user)
            })
        };
        let subscribed =
            || recorded(StateKind::Subscribed) || asked() || events::changed_state(tx, issue, user);
        let commented = || {
            tx.table::<IssueComments>()
                .children(issue.id)
                .any(|c| c.user_id == user)
                || tx
                    .table::<Reviews>()
                    .children(issue.id)
                    .any(|r| r.user_id == user && r.submitted_at.is_some())
        };
        match self {
            Filter::Assigned => assigned(),
            Filter::Created => created(),
            Filter::Mentioned => mentioned(),
            Filter::Subscribed => assigned() || created() || subscribed() || commented(),
            Filter::Everything => true,
        }
    }
}

#[derive(Serialize)]
struct Listed {
    #[serde(flatten)]
    issue: r::Issue,
    repository: r::Repository,
}

fn me(ctx: &Ctx<'_>) -> Result<Arc<Account>, ApiError> {
    match ctx.actor() {
        Actor::User { user, .. } => Ok(user.clone()),
        _ => Err(ApiError::unauthorized()),
    }
}

const SSO_HEADER: &str = "x-github-sso";

fn app_reads_issues(tx: &Tx, actor: &Actor, repo: &Repo) -> bool {
    let Actor::User { token, .. } = actor else {
        return true;
    };
    let Some(app) = token.app_id.filter(|_| token.kind == TokenKind::User) else {
        return true;
    };
    let in_scope = token
        .repo_ids
        .as_ref()
        .is_none_or(|ids| ids.contains(&repo.id));
    in_scope
        && tx
            .table::<Installations>()
            .of(app, repo.owner_id)
            .filter(|i| token.installation_id.is_none_or(|id| id == i.id))
            .is_some_and(|installation| {
                let granted = installation.permissions.get("issues");
                let held = if token.installation_id.is_some() {
                    granted.min(token.permissions.get("issues"))
                } else {
                    granted
                };
                held >= Some(&Access::Read)
            })
}

fn readable<'r>(tx: &Tx, actor: &Actor, repos: &'r [Arc<Repo>]) -> (Vec<&'r Arc<Repo>>, Vec<i64>) {
    let mut withheld: Vec<i64> = Vec::new();
    let kept = repos
        .iter()
        .filter(
            |repo| match authorize(tx, actor, &ISSUES_READ, Target::Repo(repo)) {
                Ok(()) => true,
                Err(refused) => {
                    let sso = refused
                        .headers
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case(SSO_HEADER));
                    if sso
                        && app_reads_issues(tx, actor, repo)
                        && !withheld.contains(&repo.owner_id)
                    {
                        withheld.push(repo.owner_id);
                    }
                    false
                }
            },
        )
        .collect();
    (kept, withheld)
}

fn repository(
    tx: &Tx,
    urls: &r::Urls,
    user: &Account,
    repo: &Repo,
    counted: &mut Vec<(i64, i64, i64)>,
) -> r::Repository {
    let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    let known = counted
        .iter()
        .find(|(id, _, _)| *id == repo.id)
        .map(|(_, open, forks)| (*open, *forks));
    let (open, forks) = known.unwrap_or_else(|| {
        let open = tx
            .table::<Issues>()
            .in_repo(repo.id)
            .filter(|i| i.state == IssueState::Open)
            .count();
        let forks = tx.table::<Repos>().fork_count(repo.id);
        counted.push((repo.id, count(open), count(forks)));
        (count(open), count(forks))
    });
    let owner = tx.table::<Accounts>().author(repo.owner_id);
    let mut out = r::Repository::new(urls, repo, owner);
    out.open_issues_count = open;
    out.open_issues = open;
    out.forks_count = forks;
    out.forks = forks;
    out.permissions = Some(r::RepoPermissions::of(
        repo_role(tx, user.id, repo).unwrap_or(RepoRole::Read),
    ));
    out
}

fn collaborates(repo: &Repo, user: i64) -> bool {
    repo.collaborators.iter().any(|c| c.user_id == user)
}

fn flag(ctx: &Ctx<'_>, name: &str) -> Option<bool> {
    match ctx.query().get(name) {
        None | Some("") => None,
        Some("0" | "f" | "F" | "false" | "FALSE" | "off" | "OFF") => Some(false),
        Some(_) => Some(true),
    }
}

fn no_type(ctx: &Ctx<'_>, docs: &str) -> Result<(), ApiError> {
    match ctx.query().get("type") {
        Some(value) => Err(invalid_value("Issue", "type", value).with_docs(docs)),
        None => Ok(()),
    }
}

fn listed(
    ctx: &Ctx<'_>,
    user: &Account,
    repos: &[Arc<Repo>],
    docs: &str,
) -> Result<Reply, ApiError> {
    let narrowed_away = ["collab", "orgs", "owned"]
        .iter()
        .any(|name| flag(ctx, name) == Some(false));
    let repos = if narrowed_away { &[][..] } else { repos };
    let pulls = flag(ctx, "pulls") != Some(false);
    let q = ctx.query();
    let filter = Filter::parse(q.get("filter"))?;
    let state = match q.get("state") {
        Some("closed") => Some(IssueState::Closed),
        Some("all") => None,
        _ => Some(IssueState::Open),
    };
    let since = ctx.since(docs)?;
    let wanted: Vec<&str> = label_filter(q.get("labels")).collect();
    let tx = ctx.tx();
    let (repos, withheld) = readable(tx, ctx.actor(), repos);
    let labels = tx.table::<Labels>();
    let comments = tx.table::<IssueComments>();
    let sort = q.get("sort").unwrap_or("created");
    let millis = |t: Timestamp| t.unix();
    let mut rows: Vec<(i64, &Arc<Repo>, &Arc<Issue>)> = Vec::new();
    for repo in repos {
        let label_ids: Option<Vec<i64>> = wanted
            .iter()
            .map(|name| labels.by_name(repo.id, name).map(|l| l.id))
            .collect();
        let Some(label_ids) = label_ids else {
            continue;
        };
        rows.extend(
            tx.table::<Issues>()
                .in_repo(repo.id)
                .filter(|i| pulls || i.pull.is_none())
                .filter(|i| state.is_none_or(|s| i.state == s))
                .filter(|i| since.is_none_or(|s| s.admits(i.updated_at)))
                .filter(|i| label_ids.iter().all(|l| i.label_ids.contains(l)))
                .filter(|i| filter.keeps(tx, user.id, i))
                .map(|i| {
                    let key = match sort {
                        "updated" => millis(i.updated_at),
                        "comments" => {
                            i64::try_from(comments.children(i.id).count()).unwrap_or(i64::MAX)
                        }
                        _ => millis(i.created_at),
                    };
                    (key, repo, i)
                }),
        );
    }
    rows.sort_by_key(|(key, _, i)| (*key, i.id));
    if q.get("direction") != Some("asc") {
        rows.reverse();
    }
    let urls = ctx.urls();
    let mut counted = Vec::new();
    let reply = if rows.is_empty() {
        ctx.page_params_within(&REPOSITORY_COMMENTS)?;
        Reply::json(&rows)?
    } else {
        ctx.page_within(&REPOSITORY_COMMENTS, &rows, |(_, repo, issue)| Listed {
            issue: issue_view(tx, urls, repo, &full_name(tx, repo), issue),
            repository: repository(tx, urls, user, repo, &mut counted),
        })?
    };
    if withheld.is_empty() {
        return Ok(reply);
    }
    let ids: Vec<String> = withheld.iter().map(i64::to_string).collect();
    reply.header(
        HeaderName::from_static(SSO_HEADER),
        &format!("partial-results; organizations={}", ids.join(",")),
    )
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    no_type(ctx, ALL_DOCS)?;
    let tx = ctx.tx();
    let repos: Vec<Arc<Repo>> = tx
        .table::<Repos>()
        .iter()
        .filter(|repo| repo_role(tx, user.id, repo).is_some())
        .cloned()
        .collect();
    listed(ctx, &user, &repos, ALL_DOCS)
}

pub(crate) fn list_for_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    no_type(ctx, USER_DOCS)?;
    let tx = ctx.tx();
    let repos: Vec<Arc<Repo>> = tx
        .table::<Repos>()
        .iter()
        .filter(|repo| repo.owner_id == user.id || collaborates(repo, user.id))
        .cloned()
        .collect();
    listed(ctx, &user, &repos, USER_DOCS)
}

pub(crate) fn list_for_org(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let tx = ctx.tx();
    let actor = ctx.actor();
    let org = tx
        .table::<Accounts>()
        .by_login(ctx.param("org")?)
        .filter(|a| a.kind == AccountKind::Organization)
        .filter(|org| {
            tx.table::<Memberships>()
                .of(org.id, user.id)
                .is_some_and(|m| m.state == MembershipState::Active)
        })
        .ok_or_else(ApiError::not_found)?;
    authorize(tx, actor, &ORGANIZATION, Target::Org(org))?;
    let typed = match ctx.query().get("type") {
        None => false,
        Some(t) if DEFAULT_TYPES.iter().any(|d| d.eq_ignore_ascii_case(t)) => true,
        Some(other) => return Err(invalid_value("Issue", "type", other).with_docs(ORG_DOCS)),
    };
    let repos: Vec<Arc<Repo>> = tx
        .table::<Repos>()
        .children(org.id)
        .filter(|_| !typed)
        .cloned()
        .collect();
    listed(ctx, &user, &repos, ORG_DOCS)
}
