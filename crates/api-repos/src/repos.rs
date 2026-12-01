use std::collections::HashMap;
use std::sync::Arc;

use http::Method;
use http::header::{HeaderName, LINK};
use hubdouble_admin::Registrar;
use hubdouble_auth::{
    Actor, can_see, installation_covers, installation_selects, repo_role, require_sso,
};
use hubdouble_model::{
    Account, AccountKind, ApiError, Grant, IssueState, MembershipState, QueryTime, Repo, RepoRole,
    Requirement, Scope, Timestamp, TokenKind,
};
use hubdouble_render::{RepoPermissions, Repository, SimpleUser, Urls};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Installations, Issues, Memberships, Repos, Tx};
use serde::Serialize;

use crate::METADATA;
use crate::settings::RepoSettings;

const ORG_METADATA: Requirement = Requirement {
    any_of: &[Grant::read("metadata")],
    all_of: &[],
    scope: Scope::Org,
    scopes: &[],
};

const SIGNED_IN: Requirement = Requirement {
    any_of: &[],
    all_of: &[],
    scope: Scope::User,
    scopes: &[],
};

const PUBLIC_PAGE: usize = 100;
const PUBLIC_DOCS: &str = "https://docs.github.com/rest/repos/repos#list-public-repositories";
const TYPE_DOCS: &str =
    "https://docs.github.com/rest/reference/repos#list-repositories-for-the-authenticated-user";
const OWN_DOCS: &str =
    "https://docs.github.com/rest/repos/repos#list-repositories-for-the-authenticated-user";

pub(crate) fn register(r: &mut Registrar<'_>) {
    r.rest.handle("repos/get", METADATA, get);
    r.rest.extra(
        Method::GET,
        "/repositories/{repository_id}",
        "repos/get-by-id",
        METADATA,
        get,
    );
    r.rest
        .handle("repos/list-for-org", ORG_METADATA, list_for_org);
    r.rest
        .handle("repos/list-for-user", Requirement::public(), list_for_user);
    r.rest.extra(
        Method::GET,
        "/user/{account_id}/repos",
        "repos/list-for-user-by-id",
        Requirement::public(),
        list_for_user,
    );
    r.rest
        .handle("repos/list-public", Requirement::public(), list_public);
    r.rest.handle(
        "repos/list-for-authenticated-user",
        SIGNED_IN,
        list_for_authenticated_user,
    );
}

#[derive(Serialize)]
struct MergeSettings {
    allow_update_branch: bool,
    use_squash_pr_title_as_default: bool,
    squash_merge_commit_title: &'static str,
    squash_merge_commit_message: &'static str,
    merge_commit_title: &'static str,
    merge_commit_message: &'static str,
}

#[derive(Serialize)]
pub(crate) struct FullRepository {
    #[serde(flatten)]
    repo: Repository,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    merging: Option<MergeSettings>,
    network_count: i64,
    subscribers_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    organization: Option<SimpleUser>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<Repository>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<Repository>,
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

pub(crate) fn render(tx: &Tx, urls: &Urls, actor: &Actor, r: &Repo, owner: &Account) -> Repository {
    let forks = tx
        .table::<Repos>()
        .iter()
        .filter(|f| f.fork_of == Some(r.id))
        .count();
    render_counted(tx, urls, actor, r, owner, forks)
}

fn fork_counts(tx: &Tx) -> HashMap<i64, usize> {
    let mut counts = HashMap::new();
    for parent in tx.table::<Repos>().iter().filter_map(|r| r.fork_of) {
        *counts.entry(parent).or_insert(0) += 1;
    }
    counts
}

fn render_counted(
    tx: &Tx,
    urls: &Urls,
    actor: &Actor,
    r: &Repo,
    owner: &Account,
    forks: usize,
) -> Repository {
    let mut out = Repository::new(urls, r, owner);
    let forks = count(forks);
    let open = count(
        tx.table::<Issues>()
            .in_repo(r.id)
            .filter(|i| i.state == IssueState::Open)
            .count(),
    );
    let settings = tx.table::<RepoSettings>().of(r.id);
    out.forks_count = forks;
    out.forks = forks;
    out.open_issues_count = open;
    out.open_issues = open;
    out.allow_forking = !r.is_private() || settings.allow_forking;
    out.web_commit_signoff_required = settings.web_commit_signoff_required;
    out.permissions = permissions(tx, actor, r);
    out
}

fn permissions(tx: &Tx, actor: &Actor, r: &Repo) -> Option<RepoPermissions> {
    let Actor::User { user, .. } = actor else {
        return None;
    };
    let role = repo_role(tx, user.id, r).or((!r.is_private()).then_some(RepoRole::Read))?;
    Some(RepoPermissions::of(role))
}

fn pushes(tx: &Tx, actor: &Actor, r: &Repo) -> bool {
    match actor {
        Actor::User { user, .. } => repo_role(tx, user.id, r) >= Some(RepoRole::Write),
        _ => installation_covers(actor, r),
    }
}

fn merging(tx: &Tx, r: &Repo) -> MergeSettings {
    let settings = tx.table::<RepoSettings>().of(r.id);
    MergeSettings {
        allow_update_branch: settings.allow_update_branch,
        use_squash_pr_title_as_default: r.squash_merge_commit_title
            == hubdouble_model::SquashMergeCommitTitle::PrTitle,
        squash_merge_commit_title: r.squash_merge_commit_title.as_str(),
        squash_merge_commit_message: r.squash_merge_commit_message.as_str(),
        merge_commit_title: settings.merge_commit_title.as_str(),
        merge_commit_message: settings.merge_commit_message.as_str(),
    }
}

fn ancestor(tx: &Tx, urls: &Urls, actor: &Actor, id: i64) -> Result<Option<Repository>, ApiError> {
    let r = tx
        .table::<Repos>()
        .get(id)
        .ok_or_else(|| ApiError::internal("a fork's parent is missing"))?;
    if !can_see(tx, actor, r) || require_sso(tx, actor, r).is_err() {
        return Ok(None);
    }
    Ok(Some(render(tx, urls, actor, r, crate::owner(tx, r)?)))
}

pub(crate) fn full(
    tx: &Tx,
    urls: &Urls,
    actor: &Actor,
    r: &Repo,
) -> Result<FullRepository, ApiError> {
    let owner = crate::owner(tx, r)?;
    let repos = tx.table::<Repos>();
    let root = repos.root(r.id);
    let network = count(repos.fork_count_below(root));
    let mut repo = render(tx, urls, actor, r, owner);
    repo.pushed_at = repo.pushed_at.or(repo.created_at);
    Ok(FullRepository {
        repo,
        merging: pushes(tx, actor, r).then(|| merging(tx, r)),
        network_count: network,
        subscribers_count: 0,
        organization: (owner.kind == AccountKind::Organization)
            .then(|| SimpleUser::new(urls, owner)),
        parent: r
            .fork_of
            .map(|p| ancestor(tx, urls, actor, p))
            .transpose()?
            .flatten(),
        source: (root != r.id)
            .then(|| ancestor(tx, urls, actor, root))
            .transpose()?
            .flatten(),
    })
}

fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    Ok(Reply::json(&full(ctx.tx(), ctx.urls(), ctx.actor(), repo)?)?.modified(repo.updated_at))
}

fn keep(kind: &str, tx: &Tx, actor: &Actor, r: &Repo) -> bool {
    match kind {
        "public" => !r.is_private(),
        "private" => r.is_private(),
        "forks" => r.fork_of.is_some(),
        "sources" => r.fork_of.is_none(),
        "member" => match actor {
            Actor::User { user, .. } => repo_role(tx, user.id, r).is_some(),
            _ => false,
        },
        _ => true,
    }
}

fn full_name_key(tx: &Tx, r: &Repo) -> (String, String) {
    let owner = tx
        .table::<Accounts>()
        .get(r.owner_id)
        .map_or_else(String::new, |a| a.login.to_lowercase());
    (owner, r.name.to_lowercase())
}

fn sort(tx: &Tx, repos: &mut [&Arc<Repo>], ctx: &Ctx<'_>, default: &str) {
    let query = ctx.query();
    let by = query.get("sort").unwrap_or(default);
    let by = if matches!(by, "created" | "updated" | "pushed" | "full_name") {
        by
    } else {
        default
    };
    let ascending = match query.get("direction") {
        Some("asc") => true,
        Some("desc") => false,
        _ => by == "full_name",
    };
    match by {
        "updated" => repos.sort_by_key(|r| (r.updated_at, r.id)),
        "pushed" => repos.sort_by_key(|r| (r.pushed_at, r.id)),
        "full_name" => repos.sort_by_cached_key(|r| (full_name_key(tx, r), r.id)),
        _ => repos.sort_by_key(|r| (r.created_at, r.id)),
    }
    if !ascending {
        repos.reverse();
    }
}

fn list_for_org(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let actor = ctx.actor();
    let org = tx
        .table::<Accounts>()
        .by_login(ctx.param("org")?)
        .filter(|a| a.kind == AccountKind::Organization)
        .ok_or_else(ApiError::not_found)?;
    let kind = ctx.query().get("type").unwrap_or("all");
    let mut repos: Vec<&Arc<Repo>> = tx
        .table::<Repos>()
        .children(org.id)
        .filter(|r| can_see(tx, actor, r) && keep(kind, tx, actor, r))
        .collect();
    sort(tx, &mut repos, ctx, "created");
    let urls = ctx.urls();
    let forks = fork_counts(tx);
    ctx.page(&repos, |r| {
        let forks = forks.get(&r.id).copied().unwrap_or(0);
        render_counted(tx, urls, actor, r, org, forks)
    })
}

fn rendered(
    tx: &Tx,
    urls: &Urls,
    actor: &Actor,
    r: &Repo,
    forks: &HashMap<i64, usize>,
) -> Repository {
    let owner = tx.table::<Accounts>().author(r.owner_id);
    let forks = forks.get(&r.id).copied().unwrap_or(0);
    render_counted(tx, urls, actor, r, owner, forks)
}

fn links(ctx: &Ctx<'_>, path: &str, page: usize, last: usize) -> Option<String> {
    if last <= 1 && page <= 1 {
        return None;
    }
    let mut rels: Vec<(usize, &str)> = Vec::with_capacity(4);
    if page > 1 {
        rels.push(((page - 1).min(last), "prev"));
    }
    if page < last {
        rels.push((page + 1, "next"));
    }
    if page != last {
        rels.push((last, "last"));
    }
    if page > 1 {
        rels.push((1, "first"));
    }
    let api = &ctx.urls().api;
    let entries: Vec<String> = rels
        .iter()
        .map(|(target, rel)| {
            let query = ctx.link_query("page", &target.to_string());
            format!("<{api}{path}?{query}>; rel=\"{rel}\"")
        })
        .collect();
    Some(entries.join(", "))
}

fn list_for_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let actor = ctx.actor();
    let accounts = tx.table::<Accounts>();
    let account = match ctx.params().get("account_id") {
        Some(id) => id.parse().ok().and_then(|id| accounts.get(id)),
        None => accounts.by_login(ctx.param("username")?),
    }
    .ok_or_else(ApiError::not_found)?;
    let kind = ctx.query().get("type").unwrap_or("owner");
    let mut repos: Vec<&Arc<Repo>> = tx
        .table::<Repos>()
        .iter()
        .filter(|r| !r.is_private())
        .filter(|r| {
            let owned = r.owner_id == account.id;
            match kind {
                "all" => owned || repo_role(tx, account.id, r).is_some(),
                "member" => !owned && repo_role(tx, account.id, r).is_some(),
                _ => owned,
            }
        })
        .collect();
    sort(tx, &mut repos, ctx, "full_name");
    let page = ctx.page_params()?;
    let start = (page.page - 1)
        .saturating_mul(page.per_page)
        .min(repos.len());
    let end = start.saturating_add(page.per_page).min(repos.len());
    let urls = ctx.urls();
    let forks = fork_counts(tx);
    let shown: Vec<Repository> = repos[start..end]
        .iter()
        .map(|r| rendered(tx, urls, actor, r, &forks))
        .collect();
    let reply = Reply::json(&shown)?;
    let last = repos.len().div_ceil(page.per_page).max(1);
    let path = format!("/user/{}/repos", account.id);
    match links(ctx, &path, page.page, last) {
        Some(link) => reply.header(LINK, &link),
        None => Ok(reply),
    }
}

fn list_public(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let actor = ctx.actor();
    let since = match ctx.query().get("since") {
        None | Some("") => 0,
        Some(text) if text.bytes().all(|b| b.is_ascii_digit()) => text.parse().unwrap_or(i64::MAX),
        Some(_) => {
            return Err(
                ApiError::unprocessable("The since parameter must be an integer.")
                    .with_docs(PUBLIC_DOCS),
            );
        }
    };
    let repos: Vec<&Arc<Repo>> = since
        .checked_add(1)
        .into_iter()
        .flat_map(|first| tx.table::<Repos>().since(first))
        .filter(|r| !r.is_private())
        .take(PUBLIC_PAGE)
        .collect();
    let urls = ctx.urls();
    let forks = fork_counts(tx);
    let shown: Vec<Repository> = repos
        .iter()
        .map(|r| rendered(tx, urls, actor, r, &forks))
        .collect();
    let api = &urls.api;
    let first = format!("<{api}/repositories{{?since}}>; rel=\"first\"");
    let link = match repos.last().filter(|_| repos.len() == PUBLIC_PAGE) {
        Some(last) => format!(
            "<{api}/repositories?since={}>; rel=\"next\", {first}",
            last.id
        ),
        None => first,
    };
    Reply::json(&shown)?.header(LINK, &link)
}

fn app_covers(tx: &Tx, actor: &Actor, r: &Repo) -> bool {
    let Actor::User { token, .. } = actor else {
        return true;
    };
    let Some(app) = token.app_id.filter(|_| token.kind == TokenKind::User) else {
        return true;
    };
    tx.table::<Installations>()
        .of(app, r.owner_id)
        .is_some_and(|i| i.suspended_at.is_none() && installation_selects(i, r))
}

fn affiliated(tx: &Tx, user: &Account, r: &Repo, affiliation: &str) -> bool {
    let owned = r.owner_id == user.id;
    match affiliation {
        "owner" => owned,
        "collaborator" => !owned && r.collaborators.iter().any(|c| c.user_id == user.id),
        "organization_member" => {
            let member = tx
                .table::<Memberships>()
                .of(r.owner_id, user.id)
                .is_some_and(|m| m.state == MembershipState::Active);
            let through_team = || {
                let mut without_collaborators = Repo::clone(r);
                without_collaborators.collaborators.clear();
                repo_role(tx, user.id, &without_collaborators).is_some()
            };
            !owned && (member || through_team())
        }
        _ => false,
    }
}

fn time(ctx: &Ctx<'_>, name: &str) -> Result<Option<QueryTime>, ApiError> {
    ctx.query()
        .get(name)
        .filter(|s| !s.is_empty())
        .map(|s| {
            Timestamp::parse_query(s, ctx.now()).map_err(|_| {
                ApiError::unprocessable(format!(
                    "The {name} parameter needs to be in ISO 8601 format: YYYY-MM-DDTHH:MM:SSZ"
                ))
                .with_docs(OWN_DOCS)
            })
        })
        .transpose()
}

fn list_for_authenticated_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let actor = ctx.actor();
    let Actor::User { user, .. } = actor else {
        return Err(ApiError::new(401, "Requires authentication"));
    };
    let query = ctx.query();
    let kind = query.get("type");
    if kind.is_some() && (query.get("visibility").is_some() || query.get("affiliation").is_some()) {
        return Err(ApiError::unprocessable(
            "If you specify visibility or affiliation, you cannot specify type.",
        )
        .with_docs(TYPE_DOCS));
    }
    let visibility = query.get("visibility").unwrap_or("all");
    let affiliations = query
        .get("affiliation")
        .unwrap_or("owner,collaborator,organization_member");
    let before = time(ctx, "before")?;
    let since = time(ctx, "since")?.filter(|_| before.is_none());
    let mut blocked: Vec<i64> = Vec::new();
    let mut repos: Vec<&Arc<Repo>> = tx
        .table::<Repos>()
        .iter()
        .filter(|r| repo_role(tx, user.id, r).is_some() && can_see(tx, actor, r))
        .filter(|r| app_covers(tx, actor, r))
        .filter(|r| match visibility {
            "public" => !r.is_private(),
            "private" => r.is_private(),
            _ => true,
        })
        .filter(|r| match kind {
            Some("owner") => r.owner_id == user.id,
            Some("member") => affiliated(tx, user, r, "collaborator"),
            Some("public") => !r.is_private(),
            Some("private") => r.is_private(),
            Some(_) => true,
            None => affiliations
                .split(',')
                .any(|a| affiliated(tx, user, r, a.trim())),
        })
        .filter(|r| since.is_none_or(|t| t.admits(r.updated_at)))
        .filter(|r| before.is_none_or(|t| r.updated_at <= t.at))
        .filter(|r| {
            let allowed = require_sso(tx, actor, r).is_ok();
            if !allowed && !blocked.contains(&r.owner_id) {
                blocked.push(r.owner_id);
            }
            allowed
        })
        .collect();
    sort(tx, &mut repos, ctx, "full_name");
    let urls = ctx.urls();
    let forks = fork_counts(tx);
    let reply = ctx.page(&repos, |r| rendered(tx, urls, actor, r, &forks))?;
    if blocked.is_empty() {
        return Ok(reply);
    }
    let organizations: Vec<String> = blocked.iter().map(i64::to_string).collect();
    reply.header(
        HeaderName::from_static("x-github-sso"),
        &format!("partial-results; organizations={}", organizations.join(",")),
    )
}
