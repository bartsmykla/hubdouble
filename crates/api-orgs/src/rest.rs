use std::borrow::Cow;
use std::sync::Arc;

use hubdouble_auth::{self as auth, Actor, Target};
use hubdouble_model::{Account, AccountKind, ApiError, MembershipState, Repo, Requirement, Team};
use hubdouble_render::TeamMembership;
use hubdouble_rest::{Ctx, GithubMedia, Registry, Reply, Vnd, accept_header};
use hubdouble_store::{Accounts, Memberships, Teams, Tx};

use crate::hierarchy::{TeamViewer, pushes};
use crate::team_state::TeamInvitations;
use crate::{
    COLLABORATOR_PERMISSION, ORG_MEMBER, PublicMemberships, TEAM_MEMBERSHIP, TEAM_REPOSITORY,
    TEAMS, hierarchy, members, view,
};

pub fn register(rest: &mut Registry) {
    rest.handle("orgs/check-membership-for-user", ORG_MEMBER, check_member);
    rest.handle(
        "orgs/check-public-membership-for-user",
        Requirement::public(),
        check_public_member,
    );
    rest.handle("teams/list", TEAMS, list_teams);
    rest.handle("teams/get-by-name", TEAMS, get_team);
    rest.handle(
        "teams/get-membership-for-user-in-org",
        TEAM_MEMBERSHIP,
        membership,
    );
    rest.handle(
        "teams/check-permissions-for-repo-in-org",
        TEAM_REPOSITORY,
        team_repo,
    );
    rest.handle(
        "repos/get-collaborator-permission-level",
        COLLABORATOR_PERMISSION,
        permission,
    );
    rest.extra(
        http::Method::GET,
        "/organizations/{org_id}/public_members/{username}",
        "orgs/check-public-membership-for-user-by-id",
        Requirement::public(),
        check_public_member_by_id,
    );
}

pub fn signed_in(ctx: &Ctx<'_>) -> Result<(), ApiError> {
    if matches!(ctx.actor(), Actor::Anonymous) {
        Err(ApiError::new(401, "Requires authentication"))
    } else {
        Ok(())
    }
}

pub fn organization<'a>(tx: &'a Tx, login: &str) -> Result<&'a Arc<Account>, ApiError> {
    tx.table::<Accounts>()
        .by_login(login)
        .filter(|org| org.kind == AccountKind::Organization)
        .ok_or_else(ApiError::not_found)
}

pub fn user<'a>(tx: &'a Tx, login: &str) -> Result<&'a Arc<Account>, ApiError> {
    tx.table::<Accounts>()
        .by_login(login)
        .filter(|user| user.kind != AccountKind::Organization)
        .ok_or_else(ApiError::not_found)
}

fn check_member(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let org = organization(ctx.tx(), ctx.param("org")?)?;
    let login = ctx.param("username")?;
    if members::viewer(ctx, org) == members::Viewer::Outside {
        return Reply::redirect(&format!(
            "{}/organizations/{}/public_members/{}",
            ctx.urls().api,
            org.id,
            hubdouble_render::escape(login)
        ));
    }
    let user = user(ctx.tx(), login)?;
    hierarchy::org_role(ctx.tx(), org.id, user.id).ok_or_else(ApiError::not_found)?;
    Ok(Reply::empty())
}

fn check_public_member(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let org = organization(ctx.tx(), ctx.param("org")?)?;
    public_member(ctx, org)
}

fn check_public_member_by_id(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let id = Some(ctx.param("org_id")?)
        .filter(|id| id.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|id| id.parse::<i64>().ok())
        .ok_or_else(ApiError::not_found)?;
    let org = ctx
        .tx()
        .table::<Accounts>()
        .get(id)
        .filter(|org| org.kind == AccountKind::Organization)
        .ok_or_else(ApiError::not_found)?;
    public_member(ctx, org)
}

fn public_member(ctx: &Ctx<'_>, org: &Account) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let user = user(tx, ctx.param("username")?)?;
    tx.table::<Memberships>()
        .of(org.id, user.id)
        .filter(|m| m.state == MembershipState::Active)
        .filter(|m| tx.table::<PublicMemberships>().0.contains(&m.id))
        .ok_or_else(ApiError::not_found)?;
    Ok(Reply::empty())
}

fn list_teams(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    signed_in(ctx)?;
    let org = organization(ctx.tx(), ctx.param("org")?)?;
    let teams = ctx.tx().table::<Teams>();
    let viewer = TeamViewer::new(ctx.tx(), ctx.actor(), org.id);
    if matches!(viewer, TeamViewer::Outside) {
        return Err(ApiError::forbidden("Must have admin rights to Repository.")
            .with_docs("https://docs.github.com/rest/teams/teams#list-teams"));
    }
    let items: Vec<_> = teams
        .children(org.id)
        .filter(|t| viewer.can_see(t))
        .collect();
    ctx.page(&items, |team| view::team(ctx, org, team, viewer))
}

pub fn team<'a>(ctx: &'a Ctx<'_>, org: &Account) -> Result<&'a Team, ApiError> {
    ctx.tx()
        .table::<Teams>()
        .by_slug(org.id, ctx.param("team_slug")?)
        .filter(|t| TeamViewer::new(ctx.tx(), ctx.actor(), org.id).can_see(t))
        .map(AsRef::as_ref)
        .ok_or_else(ApiError::not_found)
}

fn get_team(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    signed_in(ctx)?;
    let org = organization(ctx.tx(), ctx.param("org")?)?;
    Reply::json(&view::full_team(ctx, org, team(ctx, org)?))
}

fn membership(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    signed_in(ctx)?;
    let org = organization(ctx.tx(), ctx.param("org")?)?;
    let t = team(ctx, org)?;
    let u = user(ctx.tx(), ctx.param("username")?)?;
    Reply::json(&team_membership(ctx, t, u).ok_or_else(ApiError::not_found)?)
}

/// The user's membership of the team: active, inherited through a child team included, or
/// pending while the user's organization invitation waits.
pub fn team_membership(ctx: &Ctx<'_>, t: &Team, u: &Account) -> Option<TeamMembership> {
    let tx = ctx.tx();
    let (role, state) = match hierarchy::team_member(tx, t, u.id) {
        Some(role) => (role, "active"),
        None => (
            tx.table::<TeamInvitations>().get(t.id, u.id)?.role,
            "pending",
        ),
    };
    let plain = u
        .login
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let login = if plain {
        Cow::Borrowed(u.login.as_str())
    } else {
        Cow::Owned(hubdouble_render::escape(&u.login))
    };
    Some(TeamMembership {
        url: format!(
            "{}/organizations/{}/team/{}/memberships/{login}",
            ctx.urls().api,
            t.org_id,
            t.id,
        ),
        role: role.as_str(),
        state,
    })
}

fn team_repo(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    signed_in(ctx)?;
    let org = organization(ctx.tx(), ctx.param("org")?)?;
    auth::authorize_operation(ctx.tx(), ctx.actor(), &TEAMS, Target::Org(org), false)?;
    let t = team(ctx, org)?;
    let repo = ctx.repo()?;
    let role = hierarchy::repo_role(ctx.tx(), t, repo.id)
        .filter(|_| crate::admin_teams::org_owns(ctx.tx(), t.org_id, repo))
        .ok_or_else(ApiError::not_found)?;
    let repository_media = accept_header(ctx.headers()).is_some_and(|accept| {
        GithubMedia::of(&accept, Vnd::of(ctx.operation_id()))
            .is_some_and(|media| media.params().any(|name| name == "repository"))
    });
    if !repository_media {
        return Ok(Reply::empty());
    }
    let owner = repository_owner(ctx.tx(), repo)?;
    Reply::json(&view::team_repository(
        ctx.tx(),
        ctx.urls(),
        repo,
        owner,
        role,
    ))
}

fn repository_owner<'a>(tx: &'a Tx, repo: &Repo) -> Result<&'a Account, ApiError> {
    tx.table::<Accounts>()
        .get(repo.owner_id)
        .map(AsRef::as_ref)
        .ok_or_else(ApiError::not_found)
}

fn permission(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    signed_in(ctx)?;
    let repo = ctx.repo()?;
    if !pushes(ctx.tx(), ctx.actor(), repo) {
        return Err(ApiError::forbidden(
            "Must have push access to view collaborator permission.",
        )
        .with_docs("https://docs.github.com/rest/collaborators/collaborators#get-repository-permissions-for-a-user"));
    }
    let user = user(ctx.tx(), ctx.param("username")?)?;
    let role = auth::repo_role(ctx.tx(), user.id, repo);
    Reply::json(&view::collaborator(ctx.urls(), user, role))
}
