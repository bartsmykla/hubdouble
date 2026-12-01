use std::sync::Arc;

use hubdouble_auth::{SsoSessions, has_sso};
use hubdouble_model::{
    Account, AccountKind, ApiError, Membership, MembershipState, OrgRole, Repo, Timestamp,
};
use hubdouble_store::{Accounts, Deleted, Memberships, Repos, Teams, Tx, TxMut};

use crate::{PublicMemberships, admin_teams, events};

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
    let gone = |id: i64| doomed.iter().any(|fork| fork.id == id);
    let adopted: Vec<Repo> = tx
        .table::<Repos>()
        .iter()
        .filter(|r| r.owner_id != user.id && r.fork_of.is_some_and(gone))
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
    for fork in &doomed {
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
            events::invitation(tx, source, &membership, user, now);
        }
        (None | Some(MembershipState::Pending), MembershipState::Active) => {
            events::organization(tx, source, "member_added", &membership, user);
        }
        _ => {}
    }
    Ok(membership)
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
    if membership.state == MembershipState::Active {
        events::organization(tx, source, "member_removed", &membership, user);
        let teams: Vec<_> = tx
            .table::<Teams>()
            .children(org.id)
            .filter(|t| t.members.iter().any(|m| m.user_id == user.id))
            .cloned()
            .collect();
        for team in teams {
            admin_teams::change_member(tx, source, &team, user, now, None)?;
        }
        let repos: Vec<_> = tx
            .table::<Repos>()
            .iter()
            .filter(|r| r.collaborators.iter().any(|c| c.user_id == user.id))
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
