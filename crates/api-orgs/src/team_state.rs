use std::collections::BTreeMap;

use hubdouble_model::{RepoRole, TeamRole, Timestamp};
use hubdouble_store::{Table, TxMut};
use serde::Deserialize;

/// The repository permission that each team gives a repository added without one, as its
/// create or update set it through `permission`; a team without a row gives `pull`.
#[derive(Clone, Default)]
pub struct TeamPermissions(BTreeMap<i64, RepoRole>);

impl Table for TeamPermissions {}

impl TeamPermissions {
    #[must_use]
    pub fn of(&self, team_id: i64) -> RepoRole {
        self.0.get(&team_id).copied().unwrap_or(RepoRole::Read)
    }

    /// Whether the team has a permission other than `pull`.
    #[must_use]
    pub fn holds(&self, team_id: i64) -> bool {
        self.0.contains_key(&team_id)
    }
}

/// Sets the team's `permission`, and tells whether it changed.
pub fn set_permission(tx: &mut TxMut<'_>, team_id: i64, role: RepoRole) -> bool {
    if tx.table::<TeamPermissions>().of(team_id) == role {
        return false;
    }
    let mut table = tx.table_mut::<TeamPermissions>();
    let rows = &mut table.get_mut().0;
    if role == RepoRole::Read {
        rows.remove(&team_id);
    } else {
        rows.insert(team_id, role);
    }
    true
}

/// The `permission` of a team in the seed and the admin API, in GitHub's names.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefaultPermission {
    Pull,
    Push,
    Admin,
}

impl DefaultPermission {
    #[must_use]
    pub fn role(self) -> RepoRole {
        match self {
            DefaultPermission::Pull => RepoRole::Read,
            DefaultPermission::Push => RepoRole::Write,
            DefaultPermission::Admin => RepoRole::Admin,
        }
    }
}

pub fn legacy_permission(role: RepoRole) -> &'static str {
    match role {
        RepoRole::Read | RepoRole::Triage => "pull",
        RepoRole::Write | RepoRole::Maintain => "push",
        RepoRole::Admin => "admin",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invitation {
    pub role: TeamRole,
    pub inviter: i64,
    pub created_at: Timestamp,
}

/// The pending team memberships of users whose organization membership is still an
/// invitation, by team ID and user ID. Each becomes a team membership when the user accepts.
#[derive(Clone, Default)]
pub struct TeamInvitations(BTreeMap<(i64, i64), Invitation>);

impl Table for TeamInvitations {}

impl TeamInvitations {
    #[must_use]
    pub fn get(&self, team_id: i64, user_id: i64) -> Option<&Invitation> {
        self.0.get(&(team_id, user_id))
    }

    pub fn of_team(&self, team_id: i64) -> impl Iterator<Item = (i64, &Invitation)> {
        self.0
            .range((team_id, i64::MIN)..=(team_id, i64::MAX))
            .map(|((_, user), invitation)| (*user, invitation))
    }

    pub fn of_user(&self, user_id: i64) -> impl Iterator<Item = (i64, &Invitation)> {
        self.0
            .iter()
            .filter(move |((_, user), _)| *user == user_id)
            .map(|((team, _), invitation)| (*team, invitation))
    }

    /// Every pending team membership as its team ID, user ID and invitation.
    pub fn all(&self) -> impl Iterator<Item = (i64, i64, &Invitation)> {
        self.0
            .iter()
            .map(|((team, user), invitation)| (*team, *user, invitation))
    }
}

pub fn invite(tx: &mut TxMut<'_>, team_id: i64, user_id: i64, invitation: Invitation) {
    if tx.table::<TeamInvitations>().get(team_id, user_id) == Some(&invitation) {
        return;
    }
    tx.table_mut::<TeamInvitations>()
        .get_mut()
        .0
        .insert((team_id, user_id), invitation);
}

pub fn uninvite(tx: &mut TxMut<'_>, pairs: &[(i64, i64)]) {
    let held = tx.table::<TeamInvitations>();
    if pairs.iter().all(|pair| !held.0.contains_key(pair)) {
        return;
    }
    let mut table = tx.table_mut::<TeamInvitations>();
    let rows = &mut table.get_mut().0;
    for pair in pairs {
        rows.remove(pair);
    }
}

pub fn forget_team(tx: &mut TxMut<'_>, team_id: i64) {
    let invited: Vec<(i64, i64)> = tx
        .table::<TeamInvitations>()
        .of_team(team_id)
        .map(|(user, _)| (team_id, user))
        .collect();
    uninvite(tx, &invited);
    if tx.table::<TeamPermissions>().0.contains_key(&team_id) {
        tx.table_mut::<TeamPermissions>()
            .get_mut()
            .0
            .remove(&team_id);
    }
}

pub fn forget_user(tx: &mut TxMut<'_>, user_id: i64) {
    let invited: Vec<(i64, i64)> = tx
        .table::<TeamInvitations>()
        .of_user(user_id)
        .map(|(team, _)| (team, user_id))
        .collect();
    uninvite(tx, &invited);
    let sent: Vec<(i64, i64)> = tx
        .table::<OrgInvitations>()
        .0
        .keys()
        .filter(|(org, user)| *org == user_id || *user == user_id)
        .copied()
        .collect();
    for (org, user) in sent {
        close_invitation(tx, org, user);
    }
}

/// The time and inviter of each organization invitation, by organization and user, as the
/// invitation's own fields that every team's invitation list shows.
#[derive(Clone, Default)]
pub struct OrgInvitations(BTreeMap<(i64, i64), Sent>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sent {
    pub inviter: i64,
    pub created_at: Timestamp,
}

impl Table for OrgInvitations {}

impl OrgInvitations {
    #[must_use]
    pub fn get(&self, org_id: i64, user_id: i64) -> Option<&Sent> {
        self.0.get(&(org_id, user_id))
    }
}

pub fn open_invitation(tx: &mut TxMut<'_>, org_id: i64, user_id: i64, sent: Sent) {
    tx.table_mut::<OrgInvitations>()
        .get_mut()
        .0
        .insert((org_id, user_id), sent);
}

pub fn close_invitation(tx: &mut TxMut<'_>, org_id: i64, user_id: i64) {
    if tx.table::<OrgInvitations>().get(org_id, user_id).is_some() {
        tx.table_mut::<OrgInvitations>()
            .get_mut()
            .0
            .remove(&(org_id, user_id));
    }
}
