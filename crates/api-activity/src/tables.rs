use hubdouble_model::{ApiError, Timestamp};
use hubdouble_store::{Deleted, Entity, Rows, TxMut};

pub(crate) fn pair(repo_id: i64, user_id: i64) -> String {
    format!("{repo_id}:{user_id}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Star {
    pub(crate) id: i64,
    pub(crate) repo_id: i64,
    pub(crate) user_id: i64,
    pub(crate) starred_at: Timestamp,
}

pub(crate) type Stars = Rows<Star>;

impl Entity for Star {
    fn id(&self) -> i64 {
        self.id
    }

    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }

    fn parent_id(&self) -> Option<i64> {
        Some(self.user_id)
    }

    fn keys(&self) -> Vec<String> {
        vec![pair(self.repo_id, self.user_id)]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Subscription {
    pub(crate) id: i64,
    pub(crate) repo_id: i64,
    pub(crate) user_id: i64,
    pub(crate) ignored: bool,
    pub(crate) created_at: Timestamp,
}

pub(crate) type Subscriptions = Rows<Subscription>;

impl Entity for Subscription {
    fn id(&self) -> i64 {
        self.id
    }

    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }

    fn parent_id(&self) -> Option<i64> {
        Some(self.user_id)
    }

    fn keys(&self) -> Vec<String> {
        vec![pair(self.repo_id, self.user_id)]
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    match deleted {
        Deleted::Repo(repo) => {
            tx.table_mut::<Stars>().remove_in_repo(repo.id);
            tx.table_mut::<Subscriptions>().remove_in_repo(repo.id);
        }
        Deleted::Account(account) => {
            tx.table_mut::<Stars>().remove_children(account.id);
            tx.table_mut::<Subscriptions>().remove_children(account.id);
        }
        Deleted::Team(_) | Deleted::Environment(_) => {}
    }
    Ok(())
}
