use hubdouble_auth::{Actor, can_see, has_sso, repo_role, require_sso};
use hubdouble_model::{
    ApiError, FieldError, Grant, Installation, MembershipState, OrgRole, Repo, RepoRole,
    RepositorySelection, Requirement, Scope, Token, TokenKind,
};
use hubdouble_render::{self as render, RepoPermissions};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Installations, Memberships, Tx};
use serde::Serialize;

use crate::events;
use crate::installations::{page, paged_reply, render as render_installation, repos, selection};

const LIST_DOCS: &str = "https://docs.github.com/rest/apps/installations#list-app-installations-accessible-to-the-user-access-token";
const REPOSITORIES_DOCS: &str = "https://docs.github.com/rest/apps/installations#list-repositories-accessible-to-the-user-access-token";
const ADD_DOCS: &str =
    "https://docs.github.com/rest/apps/installations#add-a-repository-to-an-app-installation";
const REMOVE_DOCS: &str =
    "https://docs.github.com/rest/apps/installations#remove-a-repository-from-an-app-installation";

const LIST: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[],
    all_of: &[],
    scopes: &[],
};
const REPOSITORIES: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[Grant::read("metadata")],
    all_of: &[],
    scopes: &[],
};
const ADD: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[Grant::write("installation_repositories")],
    all_of: &[],
    scopes: &[],
};
const REMOVE: Requirement = Requirement {
    scopes: &["repo"],
    ..ADD
};

pub(crate) fn register(registry: &mut Registry) {
    registry.handle("apps/list-installations-for-authenticated-user", LIST, list);
    registry.handle(
        "apps/list-installation-repos-for-authenticated-user",
        REPOSITORIES,
        repositories,
    );
    registry.handle(
        "apps/add-repo-to-installation-for-authenticated-user",
        ADD,
        add,
    );
    registry.handle(
        "apps/remove-repo-from-installation-for-authenticated-user",
        REMOVE,
        remove,
    );
}

pub(crate) fn accessible(tx: &Tx, user_id: i64, installation: &Installation) -> bool {
    installation.account_id == user_id
        || tx
            .table::<Memberships>()
            .of(installation.account_id, user_id)
            .is_some_and(|m| m.state == MembershipState::Active && m.role == OrgRole::Admin)
        || repos(tx, installation, None).any(|repo| reads(tx, user_id, repo))
}

pub(crate) fn reads(tx: &Tx, user_id: i64, repo: &Repo) -> bool {
    let enforced = tx
        .table::<Accounts>()
        .get(repo.owner_id)
        .is_some_and(|owner| owner.sso_enforced);
    let passed = !repo.is_private() || !enforced || has_sso(tx, user_id, repo.owner_id);
    passed && repo_role(tx, user_id, repo).is_some()
}

fn within_scope(tx: &Tx, token: &Token, user_id: i64, installation: &Installation) -> bool {
    match token.repo_ids.as_deref() {
        Some(ids) => repos(tx, installation, Some(ids)).any(|repo| reads(tx, user_id, repo)),
        None => accessible(tx, user_id, installation),
    }
}

fn app_of(token: &Token) -> Option<i64> {
    token.app_id.filter(|_| token.kind == TokenKind::User)
}

fn reaches(token: &Token, installation: &Installation) -> bool {
    token.installation_id.is_none_or(|id| id == installation.id)
}

#[derive(Serialize)]
struct InstallationPage {
    total_count: usize,
    installations: Vec<render::Installation>,
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Actor::User { token, user } = ctx.actor() else {
        return Err(ApiError::unauthorized());
    };
    let app_id = app_of(token).ok_or_else(|| {
        ApiError::forbidden(
            "You must authenticate with an access token authorized to a GitHub App in order to list installations",
        )
        .with_docs(LIST_DOCS)
        .with_header("X-Accepted-OAuth-Scopes", "")
    })?;
    let tx = ctx.tx();
    let items = tx
        .table::<Installations>()
        .children(app_id)
        .filter(|i| reaches(token, i) && within_scope(tx, token, user.id, i));
    let params = ctx.page_params()?;
    let (installations, total_count) =
        page(params, items, |i| render_installation(tx, ctx.urls(), i))?;
    paged_reply(
        ctx,
        params,
        total_count,
        &InstallationPage {
            total_count,
            installations,
        },
    )
}

#[derive(Serialize)]
struct RepositoryPage {
    total_count: usize,
    repository_selection: &'static str,
    repositories: Vec<render::Repository>,
}

fn repositories(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Actor::User { token, user } = ctx.actor() else {
        return Err(ApiError::unauthorized());
    };
    let missing = || ApiError::not_found().with_docs(REPOSITORIES_DOCS);
    let app_id = app_of(token)
        .ok_or_else(|| missing().with_header("X-Accepted-OAuth-Scopes", "read:user, user"))?;
    let tx = ctx.tx();
    let installation = tx
        .table::<Installations>()
        .get(ctx.param_i64("installation_id")?)
        .filter(|i| i.app_id == app_id && reaches(token, i) && within_scope(tx, token, user.id, i))
        .ok_or_else(missing)?;
    if installation.suspended_at.is_some() {
        return Err(ApiError::forbidden("This installation has been suspended")
            .with_docs(REPOSITORIES_DOCS));
    }
    let owner = tx
        .table::<Accounts>()
        .get(installation.account_id)
        .ok_or_else(missing)?;
    let ids = token.repo_ids.as_deref();
    let selection = selection(installation, ids);
    let items = repos(tx, installation, ids)
        .filter(|repo| require_sso(tx, ctx.actor(), repo).is_ok())
        .filter_map(|repo| repo_role(tx, user.id, repo).map(|role| (repo, role)));
    let params = ctx.page_params()?;
    let (repositories, total_count) = page(params, items, |(repo, role)| {
        let mut rendered = render::Repository::new(ctx.urls(), repo, owner);
        rendered.permissions = Some(RepoPermissions::of(role));
        Ok(rendered)
    })?;
    paged_reply(
        ctx,
        params,
        total_count,
        &RepositoryPage {
            total_count,
            repository_selection: selection.as_str(),
            repositories,
        },
    )
}

fn add(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    change(ctx, true, ADD_DOCS)
}

fn remove(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    change(ctx, false, REMOVE_DOCS)
}

fn refused(message: &str, docs: &'static str) -> ApiError {
    ApiError::unprocessable("Validation Failed")
        .with_error(FieldError {
            resource: "Installation".to_owned(),
            field: "repository_id".to_owned(),
            code: "custom".to_owned(),
            message: Some(message.to_owned()),
            value: None,
        })
        .with_docs(docs)
}

fn change(ctx: &mut Ctx<'_>, add: bool, docs: &'static str) -> Result<Reply, ApiError> {
    let Actor::User { token, user } = ctx.actor() else {
        return Err(ApiError::unauthorized());
    };
    if app_of(token).is_some() && token.installation_id.is_some() {
        return Err(ApiError::forbidden("Resource not accessible by integration").with_docs(docs));
    }
    let missing = || ApiError::not_found().with_docs(docs);
    let tx = ctx.tx();
    let before = tx
        .table::<Installations>()
        .get(ctx.param_i64("installation_id")?)
        .filter(|i| app_of(token).is_none_or(|app| i.app_id == app))
        .map(|i| Installation::clone(i))
        .ok_or_else(missing)?;
    let repo = ctx.repo()?;
    let seen = match app_of(token) {
        Some(_) => !repo.is_private() || repo_role(tx, user.id, repo).is_some(),
        None => can_see(tx, ctx.actor(), repo),
    };
    if !seen {
        return Err(missing());
    }
    if repo.owner_id != before.account_id {
        return Err(missing());
    }
    require_sso(tx, ctx.actor(), repo).map_err(|e| e.with_docs(docs))?;
    if repo_role(tx, user.id, repo) < Some(RepoRole::Admin) {
        return Err(ApiError::forbidden("Must have admin rights to Repository.").with_docs(docs));
    }
    if app_of(token).is_some() && before.suspended_at.is_some() {
        return Err(ApiError::forbidden("This installation has been suspended").with_docs(docs));
    }
    let (repo_id, sender, now) = (repo.id, user.id, ctx.now());
    let all = before.repository_selection == RepositorySelection::All;
    if !add && all {
        return Err(refused(
            "The installation has access to all repositories of the account",
            docs,
        ));
    }
    if all || before.repo_ids.contains(&repo_id) == add {
        return Ok(Reply::empty());
    }
    if !add && repos(tx, &before, None).all(|held| held.id == repo_id) {
        return Err(refused(
            "The installation would be left without a repository",
            docs,
        ));
    }
    let mut next = before.clone();
    if add {
        next.repo_ids.push(repo_id);
        next.repo_ids.sort_unstable();
    } else {
        next.repo_ids.retain(|id| *id != repo_id);
    }
    next.updated_at = now;
    let tx = ctx.tx_mut()?;
    tx.table_mut::<Installations>().replace(next.clone())?;
    crate::installation_requests::settle(tx, next.app_id, next.account_id);
    events::repository_change(tx, &before, &next, Some(sender))?;
    Ok(Reply::empty())
}
