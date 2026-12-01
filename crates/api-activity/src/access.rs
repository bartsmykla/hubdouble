use std::sync::Arc;

use hubdouble_auth::{Actor, can_see, installation_covers, repo_role, require_sso};
use hubdouble_model::{Access, Account, ApiError, IssueState, Repo, RepoRole, TokenKind};
use hubdouble_render::{RepoPermissions, Repository, Urls};
use hubdouble_rest::Ctx;
use hubdouble_store::{Accounts, Apps, Issues, Repos, Tx};

use crate::tables::Stars;

pub(crate) fn signed_in<'c>(ctx: &'c Ctx<'_>) -> Result<&'c Arc<Account>, ApiError> {
    match ctx.actor() {
        Actor::User { user, .. } => Ok(user),
        _ => Err(ApiError::new(401, "Requires authentication")),
    }
}

pub(crate) fn sees(tx: &Tx, actor: &Actor, repo: &Repo) -> bool {
    can_see(tx, actor, repo) && require_sso(tx, actor, repo).is_ok()
}

pub(crate) fn visible_repo<'c>(ctx: &'c Ctx<'_>) -> Result<&'c Arc<Repo>, ApiError> {
    let repo = ctx.repo()?;
    if !can_see(ctx.tx(), ctx.actor(), repo) {
        return Err(ApiError::not_found());
    }
    require_sso(ctx.tx(), ctx.actor(), repo)?;
    Ok(repo)
}

pub(crate) struct AppGrant {
    pub(crate) permission: &'static str,
    pub(crate) access: Access,
    pub(crate) accepted: &'static str,
}

pub(crate) fn app_grant(ctx: &Ctx<'_>, grant: &AppGrant) -> Result<(), ApiError> {
    let AppGrant {
        permission,
        access,
        accepted,
    } = *grant;
    let Actor::User { token, .. } = ctx.actor() else {
        return Ok(());
    };
    let Some(app_id) = token.app_id.filter(|_| token.kind == TokenKind::User) else {
        return Ok(());
    };
    let held = ctx
        .tx()
        .table::<Apps>()
        .get(app_id)
        .and_then(|app| app.permissions.get(permission).copied());
    if held >= Some(access) {
        Ok(())
    } else {
        Err(
            ApiError::forbidden("Resource not accessible by integration")
                .with_header("X-Accepted-GitHub-Permissions", accepted),
        )
    }
}

pub(crate) const STAR_SCOPES: [&str; 2] = ["public_repo", "repo"];
pub(crate) const WATCH_SCOPES: [&str; 2] = ["notifications", "repo"];

pub(crate) fn classic_scope(ctx: &Ctx<'_>, accepted: &[&str]) -> Result<(), ApiError> {
    match ctx.actor() {
        Actor::User { token, .. }
            if token.kind == TokenKind::Personal
                && !token.scopes.iter().any(|s| accepted.contains(&s.as_str())) =>
        {
            Err(
                ApiError::forbidden("Resource not accessible by personal access token")
                    .with_header("X-Accepted-OAuth-Scopes", accepted.join(", ")),
            )
        }
        _ => Ok(()),
    }
}

pub(crate) fn absent(ctx: &Ctx<'_>, docs: &'static str, accepted: &[&str]) -> ApiError {
    let e = ApiError::not_found().with_docs(docs);
    match ctx.actor() {
        Actor::User { token, .. } if token.kind == TokenKind::Personal => {
            e.with_header("X-Accepted-OAuth-Scopes", accepted.join(", "))
        }
        _ => e,
    }
}

pub(crate) fn collaborators_only<'c>(
    ctx: &'c Ctx<'_>,
    docs: &'static str,
) -> Result<&'c Arc<Repo>, ApiError> {
    let repo = ctx.repo()?;
    let tx = ctx.tx();
    let actor = ctx.actor();
    let hidden = || ApiError::not_found().with_docs(docs);
    if !can_see(tx, actor, repo) {
        return Err(hidden());
    }
    require_sso(tx, actor, repo)?;
    match actor {
        Actor::Anonymous => Err(ApiError::new(401, "Requires authentication").with_docs(docs)),
        Actor::User { user, .. } if repo_role(tx, user.id, repo).is_some() => Ok(repo),
        actor if installation_covers(actor, repo) => Ok(repo),
        _ => Err(hidden()),
    }
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

pub(crate) fn stargazers(tx: &Tx, repo_id: i64) -> i64 {
    count(tx.table::<Stars>().count_in_repo(repo_id))
}

pub(crate) fn repository(tx: &Tx, urls: &Urls, actor: &Actor, r: &Repo) -> Repository {
    let owner = tx.table::<Accounts>().author(r.owner_id);
    let mut out = Repository::new(urls, r, owner);
    let stars = stargazers(tx, r.id);
    out.stargazers_count = stars;
    out.watchers_count = stars;
    out.watchers = stars;
    let forks = count(
        tx.table::<Repos>()
            .iter()
            .filter(|f| f.fork_of == Some(r.id))
            .count(),
    );
    let open = count(
        tx.table::<Issues>()
            .in_repo(r.id)
            .filter(|i| i.state == IssueState::Open)
            .count(),
    );
    out.forks_count = forks;
    out.forks = forks;
    out.open_issues_count = open;
    out.open_issues = open;
    if let Actor::User { user, .. } = actor {
        out.permissions = repo_role(tx, user.id, r)
            .or((!r.is_private()).then_some(RepoRole::Read))
            .map(RepoPermissions::of);
    }
    out
}
