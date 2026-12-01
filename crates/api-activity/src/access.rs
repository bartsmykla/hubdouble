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

pub(crate) fn app_grant(
    ctx: &Ctx<'_>,
    permission: &'static str,
    access: Access,
) -> Result<(), ApiError> {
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
            ApiError::forbidden("Resource not accessible by integration").with_header(
                "X-Accepted-GitHub-Permissions",
                format!("{permission}={}", access.as_str()),
            ),
        )
    }
}

pub(crate) fn public_repo_scope(ctx: &Ctx<'_>) -> Result<(), ApiError> {
    const WANTED: [&str; 2] = ["public_repo", "repo"];
    match ctx.actor() {
        Actor::User { token, .. }
            if token.kind == TokenKind::Personal
                && !token.scopes.iter().any(|s| WANTED.contains(&s.as_str())) =>
        {
            Err(
                ApiError::forbidden("Resource not accessible by personal access token")
                    .with_header("X-Accepted-OAuth-Scopes", WANTED.join(", ")),
            )
        }
        _ => Ok(()),
    }
}

pub(crate) fn collaborators_only(
    ctx: &Ctx<'_>,
    repo: &Repo,
    docs: &'static str,
) -> Result<(), ApiError> {
    match ctx.actor() {
        Actor::Anonymous => Err(ApiError::new(401, "Requires authentication").with_docs(docs)),
        Actor::User { user, .. } if repo_role(ctx.tx(), user.id, repo).is_some() => Ok(()),
        actor if installation_covers(actor, repo) => Ok(()),
        _ => Err(
            ApiError::forbidden("Must be an admin or a collaborator of the repository.")
                .with_docs(docs),
        ),
    }
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

pub(crate) fn stargazers(tx: &Tx, repo_id: i64) -> i64 {
    count(tx.table::<Stars>().count_in_repo(repo_id))
}

pub(crate) fn starred_repository(urls: &Urls, r: &Repo, owner: &Account, stars: i64) -> Repository {
    let mut out = Repository::new(urls, r, owner);
    out.stargazers_count = stars;
    out.watchers_count = stars;
    out.watchers = stars;
    out
}

pub(crate) fn repository(tx: &Tx, urls: &Urls, actor: &Actor, r: &Repo) -> Repository {
    let owner = tx.table::<Accounts>().author(r.owner_id);
    let mut out = starred_repository(urls, r, owner, stargazers(tx, r.id));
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
