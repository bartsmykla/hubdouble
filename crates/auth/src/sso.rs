use hubdouble_model::{AccountKind, ApiError, MembershipState};
use hubdouble_store::{Accounts, Deleted, Entity, Memberships, Rows, StoreBuilder, Tx, TxMut};

/// A user's SSO sign-in for an SSO-enforced org, made by `/orgs/{org}/sso`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsoSession {
    pub id: i64,
    pub user_id: i64,
    pub org_id: i64,
}

impl Entity for SsoSession {
    fn id(&self) -> i64 {
        self.id
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.org_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![key(self.user_id, self.org_id)]
    }
}

fn key(user_id: i64, org_id: i64) -> String {
    format!("{user_id}/{org_id}")
}

pub type SsoSessions = Rows<SsoSession>;

/// Registers the tables the choke point reads beyond the frozen ones. The server calls it on its
/// `StoreBuilder` next to `GitBuilder::new`.
pub fn register_tables(b: &mut StoreBuilder) {
    b.register_table::<SsoSessions>().on_delete(forget_sso);
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
fn forget_sso(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    if let Deleted::Account(account) = deleted {
        let id = account.id;
        tx.table_mut::<SsoSessions>()
            .remove_where(|s| s.org_id == id || s.user_id == id);
    }
    Ok(())
}

#[must_use]
pub fn has_sso(tx: &Tx, user_id: i64, org_id: i64) -> bool {
    tx.table::<SsoSessions>()
        .by_key(&key(user_id, org_id))
        .is_some()
}

/// Whether a user must pass the SSO of an account before reaching its resources: the account
/// is an organization that enforces SSO, the user has not passed it, and the user is an active
/// member of it, or, with `pending`, also a member whose invitation waits. An outside
/// collaborator needs no SSO.
#[must_use]
pub fn needs_sso(tx: &Tx, user_id: i64, org_id: i64, pending: bool) -> bool {
    tx.table::<Accounts>()
        .get(org_id)
        .is_some_and(|org| org.kind == AccountKind::Organization && org.sso_enforced)
        && !has_sso(tx, user_id, org_id)
        && tx
            .table::<Memberships>()
            .of(org_id, user_id)
            .is_some_and(|m| pending || m.state == MembershipState::Active)
}

/// Records SSO for a user and an org; recording it again changes nothing.
///
/// # Errors
///
/// Only the store's own insert error, which a fresh ID never meets.
pub fn record_sso(tx: &mut TxMut<'_>, user_id: i64, org_id: i64) -> Result<(), ApiError> {
    if has_sso(tx, user_id, org_id) {
        return Ok(());
    }
    let id = tx.next_id();
    tx.table_mut::<SsoSessions>().insert(SsoSession {
        id,
        user_id,
        org_id,
    })?;
    Ok(())
}
