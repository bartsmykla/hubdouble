use hubdouble_model::{Account, ApiError, Membership, MembershipState, OrgRole, Repo, Timestamp};
use hubdouble_store::{Deleted, Memberships, Repos, Teams, Tx, TxMut};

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
    .any(|parent| parent.owner_id == owner_id)
}

fn forked_by_another(tx: &Tx, repo_id: i64, owner_id: i64) -> bool {
    let repos = tx.table::<Repos>();
    let mut open = vec![repo_id];
    let mut visited = 0;
    while let Some(id) = open.pop().filter(|_| visited <= repos.len()) {
        visited += 1;
        for fork in repos.iter().filter(|r| r.fork_of == Some(id)) {
            if fork.owner_id != owner_id {
                return true;
            }
            open.push(fork.id);
        }
    }
    false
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
            .children(org.id)
            .filter(|r| r.collaborators.iter().any(|c| c.user_id == user.id))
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
            events::collaborator(tx, source, repo.id, user, old, None);
        }
        let forks: Vec<_> = tx
            .table::<Repos>()
            .children(user.id)
            .filter(|fork| fork.is_private() && forked_from(tx, fork, org.id))
            .filter(|fork| !forked_by_another(tx, fork.id, user.id))
            .cloned()
            .collect();
        for fork in forks {
            if tx.table::<Repos>().get(fork.id).is_some() {
                tx.delete(&Deleted::Repo(fork))?;
            }
        }
    }
    Ok(())
}
