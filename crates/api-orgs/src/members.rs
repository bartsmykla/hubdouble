use std::sync::Arc;

use hubdouble_auth::Actor;
use hubdouble_model::{
    Access, Account, AccountKind, ApiError, FieldError, Membership, MembershipState, OrgRole,
    TokenKind,
};
use hubdouble_render::{OrgMembership, SimpleUser};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Installations, Memberships, Tx};
use serde::Deserialize;

use crate::rest::{organization, user};
use crate::{
    MEMBER_READ, MEMBER_WRITE, OWN_MEMBERSHIP, PublicMemberships, SIGNED_IN, changes, events,
    hierarchy,
};

const TWO_FACTOR_AUDIT: &str = "https://docs.github.com/v3/orgs/members/#audit-two-factor-auth";

pub fn register(rest: &mut Registry) {
    rest.handle("orgs/list-members", MEMBER_READ, list);
    rest.handle("orgs/list-public-members", MEMBER_READ, list_public);
    rest.handle("orgs/remove-member", MEMBER_WRITE, remove_member);
    rest.handle("orgs/get-membership-for-user", MEMBER_READ, get);
    rest.handle("orgs/set-membership-for-user", MEMBER_WRITE, set);
    rest.handle("orgs/remove-membership-for-user", MEMBER_WRITE, remove);
    rest.handle(
        "orgs/set-public-membership-for-authenticated-user",
        OWN_MEMBERSHIP,
        publicize,
    );
    rest.handle(
        "orgs/remove-public-membership-for-authenticated-user",
        OWN_MEMBERSHIP,
        conceal,
    );
    rest.handle(
        "orgs/list-memberships-for-authenticated-user",
        SIGNED_IN,
        own_list,
    );
    rest.handle(
        "orgs/get-membership-for-authenticated-user",
        MEMBER_READ,
        own,
    );
    rest.handle(
        "orgs/update-membership-for-authenticated-user",
        OWN_MEMBERSHIP,
        accept,
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Viewer {
    Owner,
    Member,
    Outside,
}

fn installed(tx: &Tx, app_id: i64, org_id: i64) -> Option<&Arc<hubdouble_model::Installation>> {
    tx.table::<Installations>()
        .of(app_id, org_id)
        .filter(|i| i.suspended_at.is_none())
}

pub fn viewer(ctx: &Ctx<'_>, org: &Account) -> Viewer {
    match ctx.actor() {
        Actor::Installation { installation, .. } if installation.account_id == org.id => {
            Viewer::Owner
        }
        Actor::User { user, token } => {
            let reaches = token
                .app_id
                .filter(|_| token.kind == TokenKind::User)
                .is_none_or(|app| installed(ctx.tx(), app, org.id).is_some());
            match hierarchy::org_role(ctx.tx(), org.id, user.id).filter(|_| reaches) {
                Some(OrgRole::Admin) => Viewer::Owner,
                Some(OrgRole::Member) => Viewer::Member,
                None => Viewer::Outside,
            }
        }
        _ => Viewer::Outside,
    }
}

fn me(ctx: &Ctx<'_>) -> Result<Arc<Account>, ApiError> {
    match ctx.actor() {
        Actor::User { user, .. } => Ok(user.clone()),
        _ => Err(ApiError::new(401, "Requires authentication")),
    }
}

fn writes_members(ctx: &Ctx<'_>, org: &Account) -> Result<(), ApiError> {
    let Actor::User { token, .. } = ctx.actor() else {
        return Ok(());
    };
    let Some(app) = token.app_id.filter(|_| token.kind == TokenKind::User) else {
        return Ok(());
    };
    let level = installed(ctx.tx(), app, org.id).and_then(|i| i.permissions.get("members"));
    if level.is_some_and(|level| *level >= Access::Write) {
        Ok(())
    } else {
        Err(
            ApiError::forbidden("Resource not accessible by integration")
                .with_header("X-Accepted-GitHub-Permissions", "members=write"),
        )
    }
}

fn sender(ctx: &Ctx<'_>, org: &Account) -> i64 {
    ctx.actor().account().map_or(org.id, |a| a.id)
}

fn sorted<'a>(
    tx: &'a Tx,
    memberships: impl Iterator<Item = &'a Arc<Membership>>,
) -> Vec<&'a Arc<Account>> {
    let accounts = tx.table::<Accounts>();
    let mut members: Vec<_> = memberships
        .filter_map(|m| accounts.get(m.user_id))
        .collect();
    members.sort_by_cached_key(|a| a.login.to_ascii_lowercase());
    members
}

fn active(tx: &Tx, org_id: i64) -> impl Iterator<Item = &Arc<Membership>> {
    tx.table::<Memberships>()
        .children(org_id)
        .filter(|m| m.state == MembershipState::Active)
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let org = organization(tx, ctx.param("org")?)?;
    let viewer = viewer(ctx, org);
    let audit = matches!(
        ctx.query().get("filter"),
        Some("2fa_disabled" | "2fa_insecure")
    );
    if audit && viewer != Viewer::Owner {
        return Err(
            ApiError::unprocessable("Only owners can use this filter.").with_docs(TWO_FACTOR_AUDIT)
        );
    }
    let role = match ctx.query().get("role") {
        Some("admin") => Some(OrgRole::Admin),
        Some("member") => Some(OrgRole::Member),
        _ => None,
    };
    let public = &tx.table::<PublicMemberships>().0;
    let members = sorted(
        tx,
        active(tx, org.id)
            .filter(|_| !audit)
            .filter(|m| role.is_none_or(|role| m.role == role))
            .filter(|m| viewer != Viewer::Outside || public.contains(&m.id)),
    );
    ctx.page(&members, |a| SimpleUser::new(ctx.urls(), a))
}

fn list_public(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let org = organization(tx, ctx.param("org")?)?;
    let public = &tx.table::<PublicMemberships>().0;
    let members = sorted(tx, active(tx, org.id).filter(|m| public.contains(&m.id)));
    ctx.page(&members, |a| SimpleUser::new(ctx.urls(), a))
}

fn last_owner() -> ApiError {
    ApiError::forbidden("An organization must keep at least one owner.")
}

fn remove_member(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    drop_membership(ctx, false)
}

fn remove(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    drop_membership(ctx, true)
}

fn drop_membership(ctx: &mut Ctx<'_>, invitations: bool) -> Result<Reply, ApiError> {
    let org = organization(ctx.tx(), ctx.param("org")?)?.clone();
    let user = user(ctx.tx(), ctx.param("username")?)?.clone();
    let membership = ctx
        .tx()
        .table::<Memberships>()
        .of(org.id, user.id)
        .filter(|m| invitations || m.state == MembershipState::Active)
        .ok_or_else(ApiError::not_found)?;
    if changes::last_owner(ctx.tx(), membership) {
        return Err(last_owner());
    }
    let source = events::Source {
        org: &org,
        sender: sender(ctx, &org),
    };
    let now = ctx.now();
    changes::remove(ctx.tx_mut()?, &source, &user, now)?;
    Ok(Reply::empty())
}

fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let org = organization(tx, ctx.param("org")?)?;
    if viewer(ctx, org) == Viewer::Outside {
        return Err(ApiError::forbidden(format!(
            "You must be a member of {} to see membership information.",
            org.login
        )));
    }
    let user = user(tx, ctx.param("username")?)?;
    let membership = tx
        .table::<Memberships>()
        .of(org.id, user.id)
        .ok_or_else(ApiError::not_found)?;
    Reply::json(&OrgMembership::new(ctx.urls(), membership, org, user))
}

#[derive(Deserialize)]
struct RoleBody {
    role: Option<String>,
}

fn invalid(field: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "OrganizationMembership".to_owned(),
        field: field.to_owned(),
        code: "invalid".to_owned(),
        message: None,
        value: None,
    })
}

fn set(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let org = organization(ctx.tx(), ctx.param("org")?)?.clone();
    let account = ctx
        .tx()
        .table::<Accounts>()
        .by_login(ctx.param("username")?)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    let body: RoleBody = ctx.body()?;
    let role = match body.role.as_deref() {
        None | Some("member") => OrgRole::Member,
        Some("admin") => OrgRole::Admin,
        Some(_) => return Err(invalid("role")),
    };
    if account.kind != AccountKind::User {
        return Err(invalid("user"));
    }
    let previous = ctx.tx().table::<Memberships>().of(org.id, account.id);
    if role == OrgRole::Member && previous.is_some_and(|m| changes::last_owner(ctx.tx(), m)) {
        return Err(last_owner());
    }
    let state = previous.map_or(MembershipState::Pending, |m| m.state);
    let source = events::Source {
        org: &org,
        sender: sender(ctx, &org),
    };
    let now = ctx.now();
    let membership = changes::put(ctx.tx_mut()?, &source, &account, role, state, now)?;
    Reply::json(&OrgMembership::new(ctx.urls(), &membership, &org, &account))
}

fn own_public(ctx: &Ctx<'_>) -> Result<(Arc<Account>, Option<i64>), ApiError> {
    let tx = ctx.tx();
    let org = organization(tx, ctx.param("org")?)?;
    let me = me(ctx)?;
    let named = user(tx, ctx.param("username")?)?;
    if named.id != me.id {
        return Err(ApiError::forbidden(
            "You can change only your own public membership.",
        ));
    }
    writes_members(ctx, org)?;
    let membership = active(tx, org.id)
        .find(|m| m.user_id == me.id)
        .map(|m| m.id);
    Ok((org.clone(), membership))
}

fn publicize(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (org, membership) = own_public(ctx)?;
    let id = membership
        .ok_or_else(|| ApiError::forbidden(format!("You are not a member of {}.", org.login)))?;
    if !ctx.tx().table::<PublicMemberships>().0.contains(&id) {
        let mut table = ctx.tx_mut()?.table_mut::<PublicMemberships>();
        table.get_mut().0.insert(id);
    }
    Ok(Reply::empty())
}

fn conceal(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (_, membership) = own_public(ctx)?;
    if let Some(id) = membership.filter(|id| ctx.tx().table::<PublicMemberships>().0.contains(id)) {
        let mut table = ctx.tx_mut()?.table_mut::<PublicMemberships>();
        table.get_mut().0.remove(&id);
    }
    Ok(Reply::empty())
}

fn own_list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let me = me(ctx)?;
    let state = match ctx.query().get("state") {
        Some("active") => Some(MembershipState::Active),
        Some("pending") => Some(MembershipState::Pending),
        _ => None,
    };
    let accounts = tx.table::<Accounts>();
    let memberships: Vec<_> = tx
        .table::<Memberships>()
        .iter()
        .filter(|m| m.user_id == me.id && state.is_none_or(|state| m.state == state))
        .filter_map(|m| Some((m, accounts.get(m.org_id)?)))
        .collect();
    ctx.page(&memberships, |(membership, org)| {
        OrgMembership::new(ctx.urls(), membership, org, &me)
    })
}

fn own(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let org = organization(tx, ctx.param("org")?)?;
    let me = me(ctx)?;
    let membership = tx
        .table::<Memberships>()
        .of(org.id, me.id)
        .ok_or_else(ApiError::not_found)?;
    Reply::json(&OrgMembership::new(ctx.urls(), membership, org, &me))
}

#[derive(Deserialize)]
struct StateBody {
    state: Option<String>,
}

fn accept(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let org = organization(ctx.tx(), ctx.param("org")?)?.clone();
    let me = me(ctx)?;
    writes_members(ctx, &org)?;
    let body: StateBody = ctx.body()?;
    if body.state.as_deref() != Some("active") {
        return Err(invalid("state"));
    }
    let role = ctx
        .tx()
        .table::<Memberships>()
        .of(org.id, me.id)
        .ok_or_else(ApiError::not_found)?
        .role;
    let source = events::Source {
        org: &org,
        sender: me.id,
    };
    let now = ctx.now();
    let membership = changes::put(
        ctx.tx_mut()?,
        &source,
        &me,
        role,
        MembershipState::Active,
        now,
    )?;
    Reply::json(&OrgMembership::new(ctx.urls(), &membership, &org, &me))
}
