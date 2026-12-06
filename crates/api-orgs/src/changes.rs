use std::collections::HashSet;
use std::sync::Arc;

use hubdouble_auth::{SsoSessions, has_sso};
use hubdouble_model::{
    Account, AccountKind, ApiError, Membership, MembershipState, OrgRole, Repo, Team, TeamRole,
    Timestamp, Visibility,
};
use hubdouble_store::{Accounts, Deleted, Memberships, Repos, Teams, Tx, TxMut};

use crate::team_state::{self, TeamInvitations};
use crate::{PublicMemberships, admin_teams, events, hierarchy};

pub fn last_owner(tx: &Tx, membership: &Membership) -> bool {
    let owns = |m: &Membership| m.role == OrgRole::Admin && m.state == MembershipState::Active;
    owns(membership)
        && !tx
            .table::<Memberships>()
            .children(membership.org_id)
            .any(|m| m.id != membership.id && owns(m))
}

fn forked_from(tx: &Tx, fork: &Repo, owner_id: i64) -> bool {
    let repos = tx.table::<Repos>();
    std::iter::successors(fork.fork_of.and_then(|id| repos.get(id)), |parent| {
        parent.fork_of.and_then(|id| repos.get(id))
    })
    .take(repos.len())
    .find(|parent| owned_by_organization(tx, parent))
    .is_some_and(|parent| parent.owner_id == owner_id && parent.is_private())
}

fn owned_by_organization(tx: &Tx, repo: &Repo) -> bool {
    tx.table::<Accounts>()
        .get(repo.owner_id)
        .is_some_and(|owner| owner.kind == AccountKind::Organization)
}

fn delete_private_forks(tx: &mut TxMut<'_>, user: &Account, org_id: i64) -> Result<(), ApiError> {
    let doomed: Vec<Arc<Repo>> = tx
        .table::<Repos>()
        .children(user.id)
        .filter(|fork| fork.is_private() && forked_from(tx, fork, org_id))
        .cloned()
        .collect();
    delete_forks(tx, &doomed)
}

/// The IDs of the private forks, of the named private repositories or of forks below them, that
/// one of `users` owns and whose parent the owner reaches now. A change takes them before it
/// writes and hands them to [`revoke_forks`] after, so only a fork whose access the change ended
/// goes. Only the named repositories that the organization `org_id` owns or directly forked are
/// walked, as a team's grant on any other gives no access. Forks of other users, a fork that
/// another organization owns, and what lies below it, are not taken; a fork that `org_id` owns
/// is passed through.
pub fn reached_forks(tx: &Tx, org_id: i64, repo_ids: &[i64], users: &[i64]) -> Vec<i64> {
    if users.is_empty() {
        return Vec::new();
    }
    let repos = tx.table::<Repos>();
    let mut reached = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut owners: Option<std::collections::HashSet<i64>> = None;
    let mut below: Vec<i64> = repo_ids
        .iter()
        .filter(|id| {
            repos
                .get(**id)
                .is_some_and(|r| r.is_private() && admin_teams::org_owns(tx, org_id, r))
        })
        .copied()
        .collect();
    while let Some(id) = below.pop() {
        for fork in repos.forks(id) {
            let elsewhere = fork.owner_id != org_id && owned_by_organization(tx, fork);
            if elsewhere || !seen.insert(fork.id) {
                continue;
            }
            below.push(fork.id);
            if !fork.is_private() {
                continue;
            }
            let owners = owners.get_or_insert_with(|| users.iter().copied().collect());
            if owners.contains(&fork.owner_id) && reaches_parent(tx, fork) {
                reached.push(fork.id);
            }
        }
    }
    reached
}

/// Deletes each of the forks that [`reached_forks`] took whose owner no longer reaches its
/// parent, as GitHub deletes the private forks of a user who loses access to a repository. Every
/// fork of a pass is decided before any of them goes, so a fork that moves up when its parent
/// fork goes is judged against the parent it had; a fork that stays and moves up, or whose
/// grant on the parent fork went with that fork, is judged again in the next pass, until a pass
/// deletes nothing. With `cascade`, the organization whose team changed, a user's private fork
/// anywhere below a fork that goes, which its owner reached, joins the next pass too, whoever
/// owns it, as the team grants on the fork that goes, which the forks below it inherit, go with
/// it; the walk passes through that organization's own forks and stops at another
/// organization's. Without it, as when a member leaves the organization, the forks of other
/// accounts below a fork that goes stay and move up.
pub fn revoke_forks(
    tx: &mut TxMut<'_>,
    cascade: Option<i64>,
    reached: &[i64],
) -> Result<(), ApiError> {
    let mut reached = reached.to_vec();
    loop {
        let repos = tx.table::<Repos>();
        let doomed: Vec<Arc<Repo>> = reached
            .iter()
            .filter_map(|id| repos.get(*id))
            .filter(|fork| !reaches_parent(tx, fork))
            .cloned()
            .collect();
        if doomed.is_empty() {
            return Ok(());
        }
        let mut moved = Vec::new();
        let mut below: Vec<i64> = match cascade {
            Some(_) => doomed.iter().map(|gone| gone.id).collect(),
            None => Vec::new(),
        };
        let mut seen: std::collections::HashSet<i64> = below.iter().copied().collect();
        while let Some(id) = below.pop() {
            for fork in repos.forks(id) {
                let elsewhere = Some(fork.owner_id) != cascade && owned_by_organization(tx, fork);
                if elsewhere || !seen.insert(fork.id) {
                    continue;
                }
                below.push(fork.id);
                if fork.is_private() && !reached.contains(&fork.id) && reaches_parent(tx, fork) {
                    moved.push(fork.id);
                }
            }
        }
        delete_forks(tx, &doomed)?;
        reached.extend(moved);
    }
}

fn reaches_parent(tx: &Tx, fork: &Repo) -> bool {
    let repos = tx.table::<Repos>();
    let teams = tx.table::<Teams>();
    let parent_of = |repo: &Repo| repo.fork_of.and_then(|id| repos.get(id));
    let Some(parent) = parent_of(fork) else {
        return false;
    };
    hubdouble_auth::repo_role(tx, fork.owner_id, parent).is_some()
        || std::iter::successors(parent_of(parent), |repo| parent_of(repo))
            .take(repos.len())
            .any(|upstream| {
                match hierarchy::org_role(tx, upstream.owner_id, fork.owner_id) {
                    Some(OrgRole::Admin) => return true,
                    Some(_) if upstream.visibility == Visibility::Internal => return true,
                    _ => {}
                }
                let owners = |org_id: i64| {
                    upstream.owner_id == org_id
                        || parent_of(upstream).is_some_and(|above| above.owner_id == org_id)
                };
                let mut seen = HashSet::new();
                teams
                    .teams_of(fork.owner_id)
                    .filter(|team| owners(team.org_id))
                    .any(|team| {
                        std::iter::once(team)
                            .chain(hierarchy::ancestors(teams, team))
                            .take_while(|t| seen.insert(t.id))
                            .any(|t| t.repos.iter().any(|r| r.repo_id == upstream.id))
                    })
            })
}

fn delete_forks(tx: &mut TxMut<'_>, doomed: &[Arc<Repo>]) -> Result<(), ApiError> {
    let gone = |id: i64| doomed.iter().any(|fork| fork.id == id);
    let adopted: Vec<Repo> = doomed
        .iter()
        .flat_map(|fork| tx.table::<Repos>().forks(fork.id))
        .filter(|r| !gone(r.id))
        .map(|r| {
            let repos = tx.table::<Repos>();
            let parent = std::iter::successors(r.fork_of, |id| repos.get(*id)?.fork_of)
                .take(repos.len())
                .find(|id| !gone(*id));
            Repo {
                fork_of: parent,
                ..Repo::clone(r)
            }
        })
        .collect();
    for repo in adopted {
        tx.table_mut::<Repos>().replace(repo)?;
    }
    for fork in doomed {
        if tx.table::<Repos>().get(fork.id).is_some() {
            tx.delete(&Deleted::Repo(fork.clone()))?;
        }
    }
    Ok(())
}

pub fn put(
    tx: &mut TxMut<'_>,
    source: &events::Source<'_>,
    user: &Account,
    role: OrgRole,
    state: MembershipState,
    now: Timestamp,
) -> Result<Membership, ApiError> {
    let org = source.org;
    let previous = tx.table::<Memberships>().of(org.id, user.id).cloned();
    let old_state = previous.as_ref().map(|m| m.state);
    let id = previous.as_ref().map_or_else(|| tx.next_id(), |m| m.id);
    let membership = Membership {
        id,
        user_id: user.id,
        org_id: org.id,
        role,
        state,
    };
    tx.table_mut::<Memberships>().replace(membership.clone())?;
    match (old_state, state) {
        (None, MembershipState::Pending) => {
            team_state::open_invitation(
                tx,
                org.id,
                user.id,
                team_state::Sent {
                    inviter: source.sender,
                    created_at: now,
                },
            );
            events::invitation(tx, source, &membership, user, now);
        }
        (None | Some(MembershipState::Pending), MembershipState::Active) => {
            events::organization(tx, source, "member_added", &membership, user);
            team_state::close_invitation(tx, org.id, user.id);
            join_invited_teams(tx, source, user, now)?;
        }
        _ => {}
    }
    Ok(membership)
}

fn invited_teams(tx: &Tx, org_id: i64, user_id: i64) -> Vec<(Arc<Team>, TeamRole)> {
    let teams = tx.table::<Teams>();
    tx.table::<TeamInvitations>()
        .of_user(user_id)
        .filter_map(|(team, invitation)| Some((teams.get(team)?.clone(), invitation.role)))
        .filter(|(team, _)| team.org_id == org_id)
        .collect()
}

fn join_invited_teams(
    tx: &mut TxMut<'_>,
    source: &events::Source<'_>,
    user: &Account,
    now: Timestamp,
) -> Result<(), ApiError> {
    let invited = invited_teams(tx, source.org.id, user.id);
    let pairs: Vec<(i64, i64)> = invited.iter().map(|(t, _)| (t.id, user.id)).collect();
    team_state::uninvite(tx, &pairs);
    for (team, role) in invited {
        let team = tx
            .table::<Teams>()
            .get(team.id)
            .cloned()
            .ok_or_else(ApiError::not_found)?;
        admin_teams::change_member(tx, source, &team, user, now, Some(role))?;
    }
    Ok(())
}

pub fn remove(
    tx: &mut TxMut<'_>,
    source: &events::Source<'_>,
    user: &Account,
    now: Timestamp,
) -> Result<(), ApiError> {
    let org = source.org;
    let id = tx
        .table::<Memberships>()
        .of(org.id, user.id)
        .ok_or_else(ApiError::not_found)?
        .id;
    let membership = tx
        .table_mut::<Memberships>()
        .remove(id)
        .ok_or_else(ApiError::not_found)?;
    if tx.table::<PublicMemberships>().0.contains(&id) {
        tx.table_mut::<PublicMemberships>().get_mut().0.remove(&id);
    }
    let invited: Vec<(i64, i64)> = invited_teams(tx, org.id, user.id)
        .iter()
        .map(|(team, _)| (team.id, user.id))
        .collect();
    team_state::uninvite(tx, &invited);
    team_state::close_invitation(tx, org.id, user.id);
    if membership.state == MembershipState::Active {
        events::organization(tx, source, "member_removed", &membership, user);
        let teams: Vec<i64> = tx
            .table::<Teams>()
            .teams_of(user.id)
            .filter(|t| t.org_id == org.id)
            .map(|t| t.id)
            .collect();
        for id in teams {
            let Some(team) = tx.table::<Teams>().get(id).cloned() else {
                continue;
            };
            admin_teams::leave_team(tx, source, &team, user, now)?;
        }
        let repos: Vec<_> = tx
            .table::<Repos>()
            .collaborating(user.id)
            .filter(|r| {
                r.owner_id == org.id
                    || r.is_private() && !owned_by_organization(tx, r) && forked_from(tx, r, org.id)
            })
            .cloned()
            .collect();
        for repo in repos {
            let mut updated = (*repo).clone();
            let old = repo
                .collaborators
                .iter()
                .find(|c| c.user_id == user.id)
                .map(|c| c.role);
            updated.collaborators.retain(|c| c.user_id != user.id);
            updated.updated_at = now;
            tx.table_mut::<Repos>().replace(updated)?;
            let Some(owner) = tx.table::<Accounts>().get(repo.owner_id).cloned() else {
                continue;
            };
            let at_owner = events::Source {
                org: &owner,
                sender: source.sender,
            };
            events::collaborator(tx, &at_owner, repo.id, user, old, None);
        }
        delete_private_forks(tx, user, org.id)?;
        if tx.try_table::<SsoSessions>().is_some() && has_sso(tx, user.id, org.id) {
            tx.table_mut::<SsoSessions>()
                .remove_where(|s| s.user_id == user.id && s.org_id == org.id);
        }
    }
    Ok(())
}
