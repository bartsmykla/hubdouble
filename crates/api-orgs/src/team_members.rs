use std::collections::BTreeMap;
use std::sync::Arc;

use hubdouble_model::{
    Account, AccountKind, ApiError, Membership, MembershipState, OrgRole, Team, TeamRole,
};
use hubdouble_render::SimpleUser;
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Memberships, Teams};
use serde_json::{Map, Value};

use crate::hierarchy::{self, descendants};
use crate::rest::{team_membership, user};
use crate::team_state::{self, Invitation, OrgInvitations, Sent, TeamInvitations};
use crate::teams::{invalid, manages, named, not_manager, owns};
use crate::view::TeamMemberView;
use crate::{MEMBER_WRITE, TEAM_INVITATIONS, TEAMS, admin_teams, changes, events, members};

pub fn register(rest: &mut Registry) {
    rest.handle("teams/list-members-in-org", TEAMS, list_members);
    rest.handle_by_role(
        "teams/add-or-update-membership-for-user-in-org",
        MEMBER_WRITE,
        put,
    );
    rest.handle_by_role(
        "teams/remove-membership-for-user-in-org",
        MEMBER_WRITE,
        remove,
    );
    rest.handle(
        "teams/list-pending-invitations-in-org",
        TEAM_INVITATIONS,
        list_invitations,
    );
}

fn list_members(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (_, t) = named(ctx)?;
    members_of(ctx, &t)
}

/// The direct members of the team and the members of its child teams, by user ID, each with
/// the role `teams/get-membership-for-user-in-org` answers and whether it is only inherited.
pub fn members_of(ctx: &Ctx<'_>, t: &Team) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let wanted = match ctx.query().get("role") {
        Some("member") => Some(TeamRole::Member),
        Some("maintainer") => Some(TeamRole::Maintainer),
        _ => None,
    };
    let mut roles: BTreeMap<i64, (TeamRole, bool)> = descendants(tx.table::<Teams>(), t)
        .flat_map(|child| child.members.iter())
        .map(|m| (m.user_id, (TeamRole::Member, true)))
        .collect();
    roles.extend(t.members.iter().map(|m| (m.user_id, (m.role, false))));
    let accounts = tx.table::<Accounts>();
    let items: Vec<(&Arc<Account>, TeamRole, bool)> = roles
        .into_iter()
        .filter_map(|(id, (role, inherited))| {
            let role = if hierarchy::org_role(tx, t.org_id, id) == Some(OrgRole::Admin) {
                TeamRole::Maintainer
            } else {
                role
            };
            Some((accounts.get(id)?, role, inherited))
        })
        .filter(|(_, role, _)| wanted.is_none_or(|wanted| *role == wanted))
        .collect();
    ctx.page(&items, |(account, role, inherited)| TeamMemberView {
        user: SimpleUser::new(ctx.urls(), account),
        role: role.as_str(),
        inherited: *inherited,
    })
}

fn put(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (org, t) = named(ctx)?;
    put_member(ctx, &org, &t)
}

fn membership_invalid(field: &str) -> ApiError {
    invalid("TeamMember", field, "invalid")
}

/// `PUT` of a team membership. An organization member joins at once; a user outside the
/// organization, whom only an owner may add, gets an organization invitation and a pending
/// team membership that becomes active when the user accepts.
pub fn put_member(ctx: &mut Ctx<'_>, org: &Arc<Account>, t: &Arc<Team>) -> Result<Reply, ApiError> {
    if !manages(ctx, org, t) {
        return Err(not_manager());
    }
    let account = ctx
        .tx()
        .table::<Accounts>()
        .by_login(ctx.param("username")?)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    if account.kind != AccountKind::User {
        return Err(membership_invalid("user"));
    }
    let body: Map<String, Value> = ctx.body()?;
    let role = match body.get("role") {
        None => TeamRole::Member,
        Some(Value::String(role)) if role == "member" => TeamRole::Member,
        Some(Value::String(role)) if role == "maintainer" => TeamRole::Maintainer,
        Some(_) => return Err(membership_invalid("role")),
    };
    let member = hierarchy::org_role(ctx.tx(), org.id, account.id).is_some();
    if !member && !owns(ctx, org) {
        return Err(ApiError::forbidden(
            "Only organization owners can add a user outside the organization to a team.",
        ));
    }
    let invited = ctx
        .tx()
        .table::<Memberships>()
        .of(org.id, account.id)
        .is_some();
    let sender = members::sender(ctx, org);
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let source = events::Source { org, sender };
    if member {
        admin_teams::change_member(tx, &source, t, &account, now, Some(role))?;
    } else {
        let first = tx
            .table::<TeamInvitations>()
            .get(t.id, account.id)
            .copied()
            .unwrap_or(Invitation {
                role,
                inviter: sender,
                created_at: now,
            });
        team_state::invite(tx, t.id, account.id, Invitation { role, ..first });
        if !invited {
            changes::put(
                tx,
                &source,
                &account,
                OrgRole::Member,
                MembershipState::Pending,
                now,
            )?;
        }
    }
    let t = admin_teams::current(ctx.tx(), t.id)?;
    Reply::json(&team_membership(ctx, &t, &account).ok_or_else(ApiError::not_found)?)
}

fn remove(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (org, t) = named(ctx)?;
    remove_member(ctx, &org, &t)
}

/// `DELETE` of a team membership, through the same change that takes a removed organization
/// member out of the team; a pending membership is withdrawn.
pub fn remove_member(ctx: &mut Ctx<'_>, org: &Arc<Account>, t: &Team) -> Result<Reply, ApiError> {
    if !manages(ctx, org, t) {
        return Err(not_manager());
    }
    let account = user(ctx.tx(), ctx.param("username")?)?.clone();
    let sender = members::sender(ctx, org);
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let source = events::Source { org, sender };
    admin_teams::change_member(tx, &source, t, &account, now, None)?;
    Ok(Reply::empty())
}

fn list_invitations(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (org, t) = named(ctx)?;
    invitations(ctx, &org, &t)
}

/// The organization invitations that hold a pending membership of the team, oldest first, for
/// a manager of the team.
pub fn invitations(ctx: &Ctx<'_>, org: &Account, t: &Team) -> Result<Reply, ApiError> {
    if !manages(ctx, org, t) {
        return Err(not_manager());
    }
    let tx = ctx.tx();
    let accounts = tx.table::<Accounts>();
    let memberships = tx.table::<Memberships>();
    let invitations = tx.table::<TeamInvitations>();
    let sent = tx.table::<OrgInvitations>();
    let teams = tx.table::<Teams>();
    let first = |user_id: i64| -> Option<Sent> {
        if let Some(sent) = sent.get(org.id, user_id) {
            return Some(*sent);
        }
        invitations
            .of_user(user_id)
            .filter(|(team, _)| teams.get(*team).is_some_and(|t| t.org_id == org.id))
            .map(|(_, invitation)| Sent {
                inviter: invitation.inviter,
                created_at: invitation.created_at,
            })
            .min_by_key(|sent| sent.created_at)
    };
    let mut items: Vec<(&Arc<Membership>, &Arc<Account>, Sent)> = invitations
        .of_team(t.id)
        .filter_map(|(user_id, _)| {
            let membership = memberships
                .of(org.id, user_id)
                .filter(|m| m.state == MembershipState::Pending)?;
            Some((membership, accounts.get(user_id)?, first(user_id)?))
        })
        .collect();
    items.sort_by_key(|(membership, _, _)| membership.id);
    ctx.page(&items, |(membership, account, sent)| {
        events::invitation_body(
            tx,
            ctx.urls(),
            org,
            membership,
            account,
            sent.inviter,
            sent.created_at,
        )
    })
}
