use std::sync::Arc;

use http::HeaderName;
use hubdouble_auth::{self as auth, Actor, Target};
use hubdouble_model::{
    Access, Account, AccountKind, ApiError, FieldError, Membership, MembershipState, OrgRole,
    Requirement, Token, TokenKind,
};
use hubdouble_render::{OrgMembership, SimpleUser, Urls};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Installations, Memberships, Tx};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::rest::{organization, user};
use crate::{
    MEMBER_LIST, MEMBER_WRITE, MEMBERSHIP_READ, MEMBERSHIP_SCOPES, OWN_MEMBERSHIP,
    OWN_MEMBERSHIP_READ, OWN_MEMBERSHIPS, PublicMemberships, changes, events, hierarchy,
};

const TWO_FACTOR_AUDIT: &str = "https://docs.github.com/v3/orgs/members/#audit-two-factor-auth";
const OWN_MEMBERSHIPS_DOCS: &str =
    "https://docs.github.com/v3/orgs/#list-your-organization-memberships";

pub fn register(rest: &mut Registry) {
    rest.handle("orgs/list-members", Requirement::public(), list);
    rest.handle(
        "orgs/list-public-members",
        Requirement::public(),
        list_public,
    );
    rest.handle("orgs/remove-member", MEMBER_WRITE, remove_member);
    rest.handle("orgs/get-membership-for-user", MEMBERSHIP_READ, get);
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
        OWN_MEMBERSHIPS,
        own_list,
    );
    rest.handle(
        "orgs/get-membership-for-authenticated-user",
        OWN_MEMBERSHIP_READ,
        own,
    );
    rest.handle(
        "orgs/update-membership-for-authenticated-user",
        OWN_MEMBERSHIP,
        accept,
    );
}

#[derive(Serialize)]
struct MembershipAnswer {
    #[serde(flatten)]
    membership: OrgMembership,
    direct_membership: bool,
    enterprise_teams_providing_indirect_membership: [&'static str; 0],
}

fn direct(urls: &Urls, membership: &Membership, org: &Account, user: &Account) -> MembershipAnswer {
    MembershipAnswer {
        membership: OrgMembership::new(urls, membership, org, user),
        direct_membership: true,
        enterprise_teams_providing_indirect_membership: [],
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Viewer {
    Owner,
    Member,
    Outside,
}

fn installed<'t>(
    tx: &'t Tx,
    token: &Token,
    app_id: i64,
    org_id: i64,
) -> Option<&'t Arc<hubdouble_model::Installation>> {
    tx.table::<Installations>()
        .of(app_id, org_id)
        .filter(|i| i.suspended_at.is_none() && token.installation_id.is_none_or(|id| id == i.id))
}

fn scope_reaches(ctx: &Ctx<'_>, org: &Account) -> bool {
    match ctx.actor() {
        Actor::User { token, .. } if token.installation_id.is_some() => token
            .app_id
            .filter(|_| token.kind == TokenKind::User)
            .is_some_and(|app| installed(ctx.tx(), token, app, org.id).is_some()),
        _ => true,
    }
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
                .is_none_or(|app| installed(ctx.tx(), token, app, org.id).is_some());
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

pub fn app_holds(ctx: &Ctx<'_>, org: &Account, permission: &str, access: Access) -> bool {
    let level = match ctx.actor() {
        Actor::Installation {
            installation,
            token,
            ..
        } => {
            let granted = installation.permissions.get(permission);
            if token.permissions.is_empty() {
                granted
            } else {
                token.permissions.get(permission).min(granted)
            }
        }
        Actor::User { token, .. } => {
            let Some(app) = token.app_id.filter(|_| token.kind == TokenKind::User) else {
                return true;
            };
            let granted =
                installed(ctx.tx(), token, app, org.id).and_then(|i| i.permissions.get(permission));
            if token.installation_id.is_some() {
                token.permissions.get(permission).min(granted)
            } else {
                granted
            }
        }
        _ => return true,
    };
    level.is_some_and(|level| *level >= access)
}

pub fn scoped(ctx: &Ctx<'_>) -> bool {
    match ctx.actor() {
        Actor::User { token, .. } if token.kind == TokenKind::Personal => token
            .scopes
            .iter()
            .any(|scope| MEMBERSHIP_SCOPES.contains(&scope.as_str())),
        _ => true,
    }
}

pub fn sso_passed(ctx: &Ctx<'_>, org: &Account) -> bool {
    match ctx.actor() {
        Actor::User { user, .. } => !org.sso_enforced || auth::has_sso(ctx.tx(), user.id, org.id),
        _ => true,
    }
}

fn app_writes_members(ctx: &Ctx<'_>, org: &Account) -> Result<(), ApiError> {
    if app_holds(ctx, org, "members", Access::Write) {
        Ok(())
    } else {
        Err(
            ApiError::forbidden("Resource not accessible by integration")
                .with_header("X-Accepted-GitHub-Permissions", "members=write"),
        )
    }
}

fn reaches_own_membership(ctx: &Ctx<'_>, org: &Arc<Account>) -> Result<(), ApiError> {
    auth::authorize_operation(ctx.tx(), ctx.actor(), &MEMBER_LIST, Target::Org(org), false)
}

fn object(ctx: &Ctx<'_>) -> Result<Map<String, Value>, ApiError> {
    ctx.body()
}

pub fn sender(ctx: &Ctx<'_>, org: &Account) -> i64 {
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
    let folded = |account: &'a Account| account.login.bytes().map(|b| b.to_ascii_lowercase());
    members.sort_by(|a, b| folded(a).cmp(folded(b)));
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
    if !sso_passed(ctx, org) && viewer(ctx, org) != Viewer::Outside {
        auth::authorize_operation(tx, ctx.actor(), &MEMBER_LIST, Target::Org(org), true)?;
    }
    let viewer = if scoped(ctx) && app_holds(ctx, org, "members", Access::Read) {
        viewer(ctx, org)
    } else {
        Viewer::Outside
    };
    let filter = ctx.query().get("filter");
    let audit = matches!(filter, Some("2fa_disabled" | "2fa_insecure"));
    let insecure = filter == Some("2fa_insecure");
    if audit && viewer != Viewer::Owner {
        return Err(
            ApiError::unprocessable("Only owners can use this filter.").with_docs(TWO_FACTOR_AUDIT)
        );
    }
    let role = match ctx.query().get("role") {
        _ if viewer == Viewer::Outside => None,
        Some("admin") => Some(OrgRole::Admin),
        Some("member") => Some(OrgRole::Member),
        _ => None,
    };
    let public = &tx.table::<PublicMemberships>().0;
    let members = sorted(
        tx,
        active(tx, org.id)
            .filter(|_| !insecure)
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
            "You must be a member of {} to see membership information for {}.",
            org.login,
            ctx.param("username")?
        )));
    }
    let user = user(tx, ctx.param("username")?)?;
    let membership = tx
        .table::<Memberships>()
        .of(org.id, user.id)
        .ok_or_else(ApiError::not_found)?;
    Reply::json(&direct(ctx.urls(), membership, org, user))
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
    let role = match object(ctx)?.get("role") {
        None => OrgRole::Member,
        Some(Value::String(role)) if role == "member" => OrgRole::Member,
        Some(Value::String(role)) if role == "admin" => OrgRole::Admin,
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
    Reply::json(&direct(ctx.urls(), &membership, &org, &account))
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
    app_writes_members(ctx, org)?;
    let membership = tx.table::<Memberships>().of(org.id, me.id);
    if membership.is_some() {
        reaches_own_membership(ctx, org)?;
    }
    let active = membership
        .filter(|m| m.state == MembershipState::Active)
        .map(|m| m.id);
    Ok((org.clone(), active))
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
        None | Some("") => None,
        Some(_) => {
            return Err(ApiError::unprocessable(
                "If you pass a state to this endpoint, it must be either 'pending' or 'active'.",
            )
            .with_docs(OWN_MEMBERSHIPS_DOCS));
        }
    };
    let accounts = tx.table::<Accounts>();
    let (mut memberships, behind_sso): (Vec<_>, Vec<_>) = tx
        .table::<Memberships>()
        .memberships_of(me.id)
        .filter(|m| state.is_none_or(|state| m.state == state))
        .filter_map(|m| Some((m, accounts.get(m.org_id)?)))
        .filter(|(_, org)| scope_reaches(ctx, org))
        .partition(|(_, org)| sso_passed(ctx, org));
    memberships.sort_by_key(|(_, org)| org.id);
    let reply = ctx.page(&memberships, |(membership, org)| {
        direct(ctx.urls(), membership, org, &me)
    })?;
    if behind_sso.is_empty() {
        return Ok(reply);
    }
    let ids: Vec<String> = behind_sso
        .iter()
        .map(|(_, org)| org.id.to_string())
        .collect();
    reply.header(
        HeaderName::from_static("x-github-sso"),
        &format!("partial-results; organizations={}", ids.join(",")),
    )
}

fn own(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let org = organization(tx, ctx.param("org")?)?;
    let me = me(ctx)?;
    if !app_holds(ctx, org, "members", Access::Read) {
        return Err(
            ApiError::forbidden("Resource not accessible by integration")
                .with_header("X-Accepted-GitHub-Permissions", "members=read"),
        );
    }
    let membership = tx
        .table::<Memberships>()
        .of(org.id, me.id)
        .ok_or_else(ApiError::not_found)?;
    auth::authorize_operation(tx, ctx.actor(), &MEMBERSHIP_READ, Target::Org(org), false)?;
    Reply::json(&direct(ctx.urls(), membership, org, &me))
}

fn accept(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let org = organization(ctx.tx(), ctx.param("org")?)?.clone();
    let me = me(ctx)?;
    app_writes_members(ctx, &org)?;
    let role = ctx
        .tx()
        .table::<Memberships>()
        .of(org.id, me.id)
        .ok_or_else(ApiError::not_found)?
        .role;
    reaches_own_membership(ctx, &org)?;
    if object(ctx)?.get("state").and_then(Value::as_str) != Some("active") {
        return Err(invalid("state"));
    }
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
    Reply::json(&direct(ctx.urls(), &membership, &org, &me))
}
