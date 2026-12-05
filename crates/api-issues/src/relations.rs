use std::sync::Arc;

use http::StatusCode;
use hubdouble_auth::{Actor, Target, authorize};
use hubdouble_model::{ApiError, Issue, Repo, RepoRole, Requirement, Scope, Visibility};
use hubdouble_render::{self as r, Urls};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Issues, Repos, Tx};
use serde_json::{Map, Value};

use crate::issues::issue_by_number;
use crate::shared::{
    ISSUES_READ, ISSUES_WRITE, Who, full_name, issue_view, payload_urls, to_value, who,
};

pub(crate) const TRIAGE_ACCESS: &str = "Must have triage access to repository";

/// The registration of the two dependency writes, which GitHub's permission table marks as
/// public reads: the choke point passes every caller to the handler, and the handler checks
/// [`ISSUES_WRITE`] on the repository itself with [`authorize_write`].
pub(crate) const CHECKED_BY_HANDLER: Requirement = Requirement {
    any_of: &[],
    all_of: &[],
    scope: Scope::Public,
    scopes: &[],
};

/// The repository check of [`ISSUES_WRITE`] for a route registered with
/// [`CHECKED_BY_HANDLER`]: `401` for an anonymous caller whatever the repository, as the choke
/// point answers every other write, then `404` for a repository the caller cannot see and `403`
/// with `X-Accepted-GitHub-Permissions` without the grant, and last GitHub's archive `403` with
/// `docs`, the operation's documentation link; the choke point leaves the archive to the handler
/// for these routes.
pub(crate) fn authorize_write(ctx: &Ctx<'_>, docs: &str) -> Result<(), ApiError> {
    if matches!(ctx.actor(), Actor::Anonymous) {
        return Err(ApiError::new(401, "Requires authentication"));
    }
    let repo = ctx.repo()?;
    authorize(ctx.tx(), ctx.actor(), &ISSUES_WRITE, Target::Repo(repo))?;
    if repo.archived {
        return Err(ApiError::new(403, hubdouble_auth::ARCHIVED_REST).with_docs(docs));
    }
    Ok(())
}

/// An issue of any repository with its repository, found by its ID, when the actor may read
/// the issues of that repository.
pub(crate) fn readable(tx: &Tx, actor: &Actor, id: i64) -> Option<(Arc<Repo>, Arc<Issue>)> {
    let issue = tx.table::<Issues>().get(id)?.clone();
    let repo = tx.table::<Repos>().get(issue.repo_id)?.clone();
    authorize(tx, actor, &ISSUES_READ, Target::Repo(&repo)).ok()?;
    Some((repo, issue))
}

/// The issues of `ids` that the actor may read, in the order of `ids`.
pub(crate) fn readable_all(
    tx: &Tx,
    actor: &Actor,
    ids: impl IntoIterator<Item = i64>,
) -> Vec<(Arc<Repo>, Arc<Issue>)> {
    ids.into_iter()
        .filter_map(|id| readable(tx, actor, id))
        .collect()
}

/// The page of `issues`, each rendered in its own repository.
pub(crate) fn page(ctx: &Ctx<'_>, issues: &[(Arc<Repo>, Arc<Issue>)]) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let urls = ctx.urls();
    crate::shared::page_or_empty(ctx, issues, |(repo, issue)| {
        issue_view(tx, urls, repo, &full_name(tx, repo), issue)
    })
}

/// The issue of the path, the caller as a writer of its repository, and the caller's actor.
pub(crate) struct Writer {
    pub(crate) repo: Arc<Repo>,
    pub(crate) issue: Arc<Issue>,
    pub(crate) who: Who,
    pub(crate) actor: Actor,
    pub(crate) urls: Urls,
}

/// The issue of the path for a relationship write: `404` without it, `403` for a caller below
/// triage.
pub(crate) fn writer(ctx: &Ctx<'_>) -> Result<Writer, ApiError> {
    let repo = ctx.repo()?.clone();
    let issue = issue_by_number(ctx.tx(), &repo, ctx.param_i64("issue_number")?)?;
    let who = who(ctx, &repo)?;
    if !who.can(RepoRole::Triage) {
        return Err(ApiError::forbidden(TRIAGE_ACCESS));
    }
    Ok(Writer {
        repo,
        issue,
        who,
        actor: ctx.actor().clone(),
        urls: ctx.urls().clone(),
    })
}

/// Whether the caller may change the relationships of the issues of `repo`, a repository other
/// than the path's, answered as the choke point answers it for the path's: the `issues` write
/// grant on it (`404` or `403` with `X-Accepted-GitHub-Permissions`), then GitHub's archive
/// `403` with `docs`, the operation's documentation link, then triage for a user (`403`).
pub(crate) fn may_change(
    tx: &Tx,
    actor: &Actor,
    repo: &Arc<Repo>,
    docs: &str,
) -> Result<(), ApiError> {
    authorize(tx, actor, &ISSUES_WRITE, Target::Repo(repo))?;
    if repo.archived {
        return Err(ApiError::new(403, hubdouble_auth::ARCHIVED_REST).with_docs(docs));
    }
    if let Actor::User { user, .. } = actor
        && hubdouble_auth::repo_role(tx, user.id, repo).unwrap_or(RepoRole::Read) < RepoRole::Triage
    {
        return Err(ApiError::forbidden(TRIAGE_ACCESS));
    }
    Ok(())
}

/// Whether a delivery to `to` may carry an issue of `other`: one of the same repository or of
/// a public one. Any App of `to` may get the delivery, also one that cannot see `other`.
pub(crate) fn shown_in(to: &Repo, other: &Repo) -> bool {
    to.id == other.id || other.visibility == Visibility::Public
}

/// The issue of the path for a relationship read: `404` without it.
pub(crate) fn path_issue(ctx: &Ctx<'_>) -> Result<(Arc<Repo>, Arc<Issue>), ApiError> {
    let repo = ctx.repo()?.clone();
    let issue = issue_by_number(ctx.tx(), &repo, ctx.param_i64("issue_number")?)?;
    Ok((repo, issue))
}

/// The IDs of the issues of `repo`, which a deletion subscriber reads before the issues go.
pub(crate) fn issues_in(tx: &Tx, repo: i64) -> impl Iterator<Item = i64> + '_ {
    tx.table::<Issues>().in_repo(repo).map(|i| i.id)
}

/// The issue as it stands now, rendered in its repository.
pub(crate) fn current(tx: &Tx, id: i64) -> Option<(Arc<Repo>, Arc<Issue>)> {
    let issue = tx.table::<Issues>().get(id)?.clone();
    let repo = tx.table::<Repos>().get(issue.repo_id)?.clone();
    Some((repo, issue))
}

/// The issue of `id` as the answer.
pub(crate) fn reply(tx: &Tx, urls: &Urls, id: i64, status: StatusCode) -> Result<Reply, ApiError> {
    let (repo, issue) = current(tx, id).ok_or_else(ApiError::not_found)?;
    let view = issue_view(tx, urls, &repo, &full_name(tx, &repo), &issue);
    Ok(Reply::json(&view)?.status(status))
}

/// [`reply`] with the issue's URL in `Location`, where GitHub documents it.
pub(crate) fn located(
    tx: &Tx,
    urls: &Urls,
    id: i64,
    status: StatusCode,
) -> Result<Reply, ApiError> {
    let (repo, issue) = current(tx, id).ok_or_else(ApiError::not_found)?;
    let view = issue_view(tx, urls, &repo, &full_name(tx, &repo), &issue);
    Reply::json(&view)?
        .status(status)
        .header(http::header::LOCATION, &view.url)
}

/// The webhook form of an issue, as it stands now.
pub(crate) fn issue_value(tx: &Tx, id: i64) -> Result<Value, ApiError> {
    let (repo, issue) = current(tx, id).ok_or_else(ApiError::not_found)?;
    to_value(&issue_view(
        tx,
        &payload_urls(tx),
        &repo,
        &full_name(tx, &repo),
        &issue,
    ))
}

/// The webhook form of a repository, GitHub's `repository`.
pub(crate) fn repo_value(tx: &Tx, repo: &Repo) -> Result<Value, ApiError> {
    let owner = tx
        .table::<Accounts>()
        .get(repo.owner_id)
        .ok_or_else(ApiError::not_found)?;
    to_value(&r::Repository::new(&payload_urls(tx), repo, owner))
}

/// A payload built from `(name, value)` members in order.
pub(crate) fn members(entries: Vec<(&str, Value)>) -> Map<String, Value> {
    entries
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
}

/// Whether `issue` is a pull request, which takes no issue relationship.
pub(crate) fn refuse_pull(issue: &Issue, message: &str) -> Result<(), ApiError> {
    if issue.pull.is_some() {
        return Err(ApiError::unprocessable(message));
    }
    Ok(())
}
