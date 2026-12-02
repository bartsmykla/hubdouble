mod admin;
mod admin_teams;
mod changes;
mod events;
mod graphql;
mod hierarchy;
mod members;
mod organization;
mod rest;
mod view;

use std::collections::BTreeSet;

pub use hierarchy::TeamViewer;
pub use organization::OrgSettings;

use hubdouble_admin::Registrar;
use hubdouble_model::{ApiError, Grant, Requirement, Scope};
use hubdouble_store::{Deleted, Memberships, Table, TxMut};

#[derive(Clone, Default)]
struct PublicMemberships(BTreeSet<i64>);

impl Table for PublicMemberships {}

const MEMBERS: Requirement = Requirement {
    any_of: &[Grant::read("members")],
    all_of: &[],
    scope: Scope::Org,
    scopes: &["read:org"],
};

const METADATA: Requirement = Requirement {
    any_of: &[Grant::read("metadata")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &["repo", "public_repo"],
};

const ORG_MEMBER: Requirement = Requirement {
    scopes: &["read:org", "repo", "user"],
    ..MEMBERS
};

const MEMBER_LIST: Requirement = Requirement {
    scopes: &[],
    ..MEMBERS
};

const MEMBERSHIP_SCOPES: &[&str] = &["admin:org", "read:org", "repo", "user", "write:org"];

const MEMBERSHIP_READ: Requirement = Requirement {
    scopes: MEMBERSHIP_SCOPES,
    ..MEMBERS
};

const OWN_MEMBERSHIP_READ: Requirement = Requirement {
    scope: Scope::User,
    ..MEMBERSHIP_READ
};

const MEMBER_WRITE: Requirement = Requirement {
    any_of: &[Grant::write("members")],
    all_of: &[],
    scope: Scope::Org,
    scopes: &["admin:org", "write:org"],
};

const OWN_MEMBERSHIP: Requirement = Requirement {
    scope: Scope::User,
    ..MEMBER_WRITE
};

const OWN_MEMBERSHIPS: Requirement = Requirement {
    any_of: &[],
    all_of: &[],
    scope: Scope::User,
    scopes: MEMBERSHIP_SCOPES,
};

const ORGANIZATION: Requirement = Requirement {
    scopes: &["admin:org"],
    ..Requirement::public()
};

const ORGANIZATION_WRITE: Requirement = Requirement {
    any_of: &[Grant::write("organization_administration")],
    all_of: &[],
    scope: Scope::Org,
    scopes: &["admin:org", "repo"],
};

const TEAMS: Requirement = Requirement {
    scopes: &["admin:org", "read:org", "repo", "user", "write:org"],
    ..MEMBERS
};

const TEAM_MEMBERSHIP: Requirement = Requirement {
    scopes: &["admin:org", "read:org", "repo", "write:org"],
    ..MEMBERS
};

const COLLABORATOR_PERMISSION: Requirement = Requirement {
    scopes: &[],
    ..METADATA
};

const TEAM_REPOSITORY: Requirement = Requirement {
    any_of: MEMBERS.any_of,
    all_of: &[],
    scopes: &[],
    ..METADATA
};

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    let Deleted::Account(account) = deleted else {
        return Ok(());
    };
    if tx.table::<OrgSettings>().holds(account.id) {
        tx.table_mut::<OrgSettings>().get_mut().forget(account.id);
    }
    let memberships = tx.table::<Memberships>();
    let public = tx.table::<PublicMemberships>();
    let gone: Vec<i64> = memberships
        .children(account.id)
        .chain(memberships.memberships_of(account.id))
        .map(|m| m.id)
        .filter(|id| public.0.contains(id))
        .collect();
    if !gone.is_empty() {
        let mut public = tx.table_mut::<PublicMemberships>();
        for id in gone {
            public.get_mut().0.remove(&id);
        }
    }
    Ok(())
}

pub fn register(r: &mut Registrar<'_>) {
    r.store
        .register_table::<PublicMemberships>()
        .register_table::<OrgSettings>()
        .on_delete(forget);
    rest::register(r.rest);
    members::register(r.rest);
    organization::register(r.rest);
    graphql::register(r.gql);
    admin::register(r.admin);
}
