use std::sync::Arc;

use http::HeaderName;
use hubdouble_auth::{
    Actor, can_see, installation_covers, installation_selects, repo_role, require_sso,
};
use hubdouble_model::{
    Access, Account, ApiError, IssueState, Repo, RepoRole, Token, TokenKind, Visibility,
};
use hubdouble_render::{RepoPermissions, Repository, Urls};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Apps, Installations, Issues, Repos, Tx};

use crate::tables::Stars;

const ACCEPTED_SCOPES: HeaderName = HeaderName::from_static("x-accepted-oauth-scopes");

pub(crate) fn signed_in<'c>(ctx: &'c Ctx<'_>) -> Result<&'c Arc<Account>, ApiError> {
    match ctx.actor() {
        Actor::User { user, .. } => Ok(user),
        _ => Err(ApiError::new(401, "Requires authentication")),
    }
}

pub(crate) fn oauth_reaches(actor: &Actor, repo: &Repo) -> bool {
    match actor {
        Actor::User { token, .. } if token.kind == TokenKind::User && token.app_id.is_none() => {
            !repo.is_private() || token.scopes.iter().any(|s| s == "repo")
        }
        _ => true,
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

fn installed_on(tx: &Tx, token: &Token, app_id: i64, repo: &Repo) -> bool {
    let in_scope = token
        .repo_ids
        .as_ref()
        .is_none_or(|ids| ids.contains(&repo.id));
    in_scope
        && tx
            .table::<Installations>()
            .of(app_id, repo.owner_id)
            .is_some_and(|i| {
                i.suspended_at.is_none()
                    && installation_selects(i, repo)
                    && token.installation_id.is_none_or(|id| id == i.id)
            })
}

fn app_reaches(tx: &Tx, token: &Token, repo: &Repo) -> bool {
    token
        .app_id
        .filter(|_| token.kind == TokenKind::User)
        .is_none_or(|app_id| installed_on(tx, token, app_id, repo))
}

pub(crate) fn account_id(tx: &Tx, login: &str, docs: &'static str) -> Result<i64, ApiError> {
    let ghost = Account::ghost();
    tx.table::<Accounts>()
        .by_login(login)
        .map(|a| a.id)
        .or_else(|| Account::is_ghost(0, login).then_some(ghost.id))
        .ok_or_else(|| ApiError::not_found().with_docs(docs))
}

pub(crate) fn app_grant(ctx: &Ctx<'_>, grant: &AppGrant) -> Result<(), ApiError> {
    app_grant_on(ctx, grant, None)
}

pub(crate) fn app_grant_on(
    ctx: &Ctx<'_>,
    grant: &AppGrant,
    repo: Option<&Repo>,
) -> Result<(), ApiError> {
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
    let tx = ctx.tx();
    let of_app = tx
        .table::<Apps>()
        .get(app_id)
        .and_then(|app| app.permissions.get(permission).copied());
    let held = if token.installation_id.is_some() {
        of_app.min(token.permissions.get(permission).copied())
    } else {
        of_app
    };
    let installed = repo.is_none_or(|repo| installed_on(tx, token, app_id, repo));
    if installed && held >= Some(access) {
        Ok(())
    } else {
        Err(
            ApiError::forbidden("Resource not accessible by integration")
                .with_header("X-Accepted-GitHub-Permissions", accepted),
        )
    }
}

pub(crate) const STAR_SCOPES: [&str; 2] = ["public_repo", "repo"];
pub(crate) const PRIVATE_STAR_SCOPES: [&str; 1] = ["repo"];
pub(crate) const WATCH_SCOPES: [&str; 2] = ["notifications", "repo"];

pub(crate) fn classic_scope(ctx: &Ctx<'_>, accepted: &[&str]) -> Result<(), ApiError> {
    match ctx.actor() {
        Actor::User { token, .. }
            if is_classic(token)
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

fn is_classic(token: &Token) -> bool {
    !(token.kind == TokenKind::User && token.app_id.is_some())
}

fn classic(ctx: &Ctx<'_>) -> bool {
    matches!(ctx.actor(), Actor::User { token, .. } if is_classic(token))
}

pub(crate) fn absent(ctx: &Ctx<'_>, docs: &'static str, accepted: &[&str]) -> ApiError {
    naming_scopes(ctx, ApiError::not_found().with_docs(docs), accepted)
}

pub(crate) fn naming_scopes(ctx: &Ctx<'_>, e: ApiError, accepted: &[&str]) -> ApiError {
    if classic(ctx) {
        e.with_header("X-Accepted-OAuth-Scopes", accepted.join(", "))
    } else {
        e
    }
}

pub(crate) fn scoped(ctx: &Ctx<'_>, reply: Reply, accepted: &[&str]) -> Result<Reply, ApiError> {
    if classic(ctx) {
        reply.header(ACCEPTED_SCOPES, &accepted.join(", "))
    } else {
        Ok(reply)
    }
}

fn granted_role(tx: &Tx, user_id: i64, repo: &Repo) -> bool {
    if repo.visibility != Visibility::Internal {
        return repo_role(tx, user_id, repo).is_some();
    }
    let private = Repo {
        visibility: Visibility::Private,
        ..repo.clone()
    };
    repo_role(tx, user_id, &private).is_some()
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
        return Err(ApiError::not_found());
    }
    require_sso(tx, actor, repo)?;
    match actor {
        Actor::Anonymous => Err(ApiError::new(401, "Requires authentication").with_docs(docs)),
        Actor::App { .. } => Err(
            ApiError::forbidden("Resource not accessible by integration").with_header(
                "X-Accepted-GitHub-Permissions",
                "metadata=read; contents=write",
            ),
        ),
        Actor::User { user, token }
            if granted_role(tx, user.id, repo) && app_reaches(tx, token, repo) =>
        {
            Ok(repo)
        }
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
    let forks = count(tx.table::<Repos>().fork_count(r.id));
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
