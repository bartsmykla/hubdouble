use std::sync::Arc;

use hubdouble_api_pulls::{StateEvents, StateKind};
use hubdouble_auth::{Actor, Target, authorize, repo_role};
use hubdouble_model::{
    Account, AccountKind, ApiError, Issue, IssueState, MembershipState, Repo, RepoRole,
    Requirement, Scope, Timestamp,
};
use hubdouble_render as r;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, IssueComments, Issues, Labels, Memberships, Repos, Tx};
use serde::Serialize;

use crate::issues::DEFAULT_TYPES;
use crate::shared::{ISSUES_READ, full_name, invalid_value, issue_view};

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
        let subscribed = || recorded(StateKind::Subscribed);
        let commented = || {
            tx.table::<IssueComments>()
                .children(issue.id)
                .any(|c| c.user_id == user)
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

fn readable(tx: &Tx, actor: &Actor, repo: &Arc<Repo>) -> bool {
    authorize(tx, actor, &ISSUES_READ, Target::Repo(repo)).is_ok()
}

fn is_org(tx: &Tx, account_id: i64) -> bool {
    tx.table::<Accounts>()
        .get(account_id)
        .is_some_and(|a| a.kind == AccountKind::Organization)
}

fn collaborates(repo: &Repo, user: i64) -> bool {
    repo.collaborators.iter().any(|c| c.user_id == user)
}

fn flag(ctx: &Ctx<'_>, name: &str) -> Option<bool> {
    match ctx.query().get(name) {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    }
}

fn listed(
    ctx: &Ctx<'_>,
    user: &Account,
    repos: &[Arc<Repo>],
    pulls: bool,
    docs: &str,
) -> Result<Reply, ApiError> {
    let q = ctx.query();
    let filter = Filter::parse(q.get("filter"))?;
    let state = match q.get("state") {
        Some("closed") => Some(IssueState::Closed),
        Some("all") => None,
        _ => Some(IssueState::Open),
    };
    let since = ctx.since(docs)?.map(|s| s.at);
    let wanted: Vec<&str> = q
        .get("labels")
        .into_iter()
        .flat_map(|l| l.split(','))
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .collect();
    let tx = ctx.tx();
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
                .filter(|i| since.is_none_or(|s| i.updated_at >= s))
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
    let accounts = tx.table::<Accounts>();
    ctx.page(&rows, |(_, repo, issue)| {
        let mut repository = r::Repository::new(urls, repo, accounts.author(repo.owner_id));
        let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        let open = tx
            .table::<Issues>()
            .in_repo(repo.id)
            .filter(|i| i.state == IssueState::Open)
            .count();
        let forks = tx
            .table::<Repos>()
            .iter()
            .filter(|f| f.fork_of == Some(repo.id))
            .count();
        repository.open_issues_count = count(open);
        repository.open_issues = count(open);
        repository.forks_count = count(forks);
        repository.forks = count(forks);
        repository.permissions = Some(r::RepoPermissions::of(
            repo_role(tx, user.id, repo).unwrap_or(RepoRole::Read),
        ));
        Listed {
            issue: issue_view(tx, urls, repo, &full_name(tx, repo), issue),
            repository,
        }
    })
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let tx = ctx.tx();
    let actor = ctx.actor();
    let (collab, orgs, owned) = (flag(ctx, "collab"), flag(ctx, "orgs"), flag(ctx, "owned"));
    let kept = |flag: Option<bool>| flag != Some(false);
    let repos: Vec<Arc<Repo>> = tx
        .table::<Repos>()
        .iter()
        .filter(|repo| {
            let owns = repo.owner_id == user.id;
            let Some(role) = repo_role(tx, user.id, repo) else {
                return false;
            };
            (kept(owned) || role < RepoRole::Admin)
                && (kept(orgs) || !is_org(tx, repo.owner_id))
                && (kept(collab) || owns)
        })
        .filter(|repo| readable(tx, actor, repo))
        .cloned()
        .collect();
    let pulls = flag(ctx, "pulls") != Some(false);
    listed(ctx, &user, &repos, pulls, ALL_DOCS)
}

pub(crate) fn list_for_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let tx = ctx.tx();
    let actor = ctx.actor();
    let repos: Vec<Arc<Repo>> = tx
        .table::<Repos>()
        .iter()
        .filter(|repo| repo.owner_id == user.id || collaborates(repo, user.id))
        .filter(|repo| readable(tx, actor, repo))
        .cloned()
        .collect();
    listed(ctx, &user, &repos, true, USER_DOCS)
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
        None | Some("none") => false,
        Some(t) if t == "*" || DEFAULT_TYPES.iter().any(|d| d.eq_ignore_ascii_case(t)) => true,
        Some(other) => return Err(invalid_value("Issue", "type", other).with_docs(FILTER_DOCS)),
    };
    let repos: Vec<Arc<Repo>> = tx
        .table::<Repos>()
        .children(org.id)
        .filter(|_| !typed)
        .filter(|repo| readable(tx, actor, repo))
        .cloned()
        .collect();
    listed(ctx, &user, &repos, true, ORG_DOCS)
}
