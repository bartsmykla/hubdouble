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
        Deleted::Team(_) | Deleted::Environment(_) | Deleted::Installation(_) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use hubdouble_model::{
        Repo, SquashMergeCommitMessage, SquashMergeCommitTitle, Visibility, node_id,
    };
    use hubdouble_store::StoreBuilder;

    use super::*;

    fn repo(id: i64) -> Repo {
        Repo {
            id,
            node_id: node_id::entity(node_id::REPOSITORY, id),
            owner_id: 1,
            name: format!("repo-{id}"),
            description: None,
            homepage: None,
            language: None,
            topics: Vec::new(),
            visibility: Visibility::Public,
            fork_of: None,
            default_branch: "main".to_owned(),
            archived: false,
            disabled: false,
            is_template: false,
            has_issues: true,
            has_projects: true,
            has_wiki: true,
            has_discussions: false,
            allow_merge_commit: true,
            allow_squash_merge: true,
            allow_rebase_merge: true,
            squash_merge_commit_title: SquashMergeCommitTitle::CommitOrPrTitle,
            squash_merge_commit_message: SquashMergeCommitMessage::CommitMessages,
            allow_auto_merge: false,
            delete_branch_on_merge: false,
            collaborators: Vec::new(),
            created_at: Timestamp::SEED,
            updated_at: Timestamp::SEED,
            pushed_at: None,
        }
    }

    #[test]
    fn a_deleted_repository_takes_its_stars_and_subscriptions_and_leaves_the_others()
    -> Result<(), ApiError> {
        // Given two users who each starred and watch two repositories
        let mut builder = StoreBuilder::new();
        builder
            .register_table::<Stars>()
            .register_table::<Subscriptions>();
        let store = builder.build();
        store.update(|tx| {
            for (id, repo_id, user_id) in [(1, 10, 100), (2, 10, 101), (3, 11, 100), (4, 11, 101)] {
                tx.table_mut::<Stars>().insert(Star {
                    id,
                    repo_id,
                    user_id,
                    starred_at: Timestamp::SEED,
                })?;
                tx.table_mut::<Subscriptions>().insert(Subscription {
                    id,
                    repo_id,
                    user_id,
                    ignored: false,
                    created_at: Timestamp::SEED,
                })?;
            }
            Ok(())
        })?;

        // When the first repository is deleted
        store.update(|tx| forget(tx, &Deleted::Repo(Arc::new(repo(10)))))?;

        // Then only the rows of the second repository are left
        store.view(|tx| {
            let stars: Vec<i64> = tx.table::<Stars>().iter().map(|s| s.id).collect();
            let subscriptions: Vec<i64> =
                tx.table::<Subscriptions>().iter().map(|s| s.id).collect();
            assert_eq!(stars, [3, 4]);
            assert_eq!(subscriptions, [3, 4]);
            assert_eq!(tx.table::<Stars>().count_in_repo(10), 0);
            Ok(())
        })
    }
}
