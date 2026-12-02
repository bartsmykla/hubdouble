use hubdouble_model::{ApiError, Timestamp};
use hubdouble_store::{Deleted, Entity, Rows, TxMut};

pub(crate) const SUBSCRIBED: &str = "subscribed";
pub(crate) const MANUAL: &str = "manual";
pub(crate) const MENTION: &str = "mention";
pub(crate) const AUTHOR: &str = "author";
pub(crate) const COMMENT: &str = "comment";
pub(crate) const ASSIGN: &str = "assign";
pub(crate) const REVIEW_REQUESTED: &str = "review_requested";
pub(crate) const STATE_CHANGE: &str = "state_change";

pub(crate) const REASONS: [&str; 16] = [
    "agent_session_finished",
    "approval_requested",
    ASSIGN,
    AUTHOR,
    "ci_activity",
    COMMENT,
    "invitation",
    MANUAL,
    "member_feature_requested",
    MENTION,
    REVIEW_REQUESTED,
    "security_advisory_credit",
    "security_alert",
    STATE_CHANGE,
    SUBSCRIBED,
    "team_mention",
];

pub(crate) fn reason(name: &str) -> Option<&'static str> {
    REASONS.into_iter().find(|r| *r == name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Latest {
    IssueComment(i64),
    ReviewComment(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Subject {
    Issue {
        issue_id: i64,
        number: i64,
        pull: bool,
        title: String,
    },
    Other {
        kind: String,
        title: String,
        url: String,
        latest_comment_url: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Following {
    pub(crate) reason: &'static str,
    pub(crate) ignored: bool,
    pub(crate) created_at: Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Notice {
    pub(crate) reason: &'static str,
    pub(crate) updated_at: Timestamp,
    pub(crate) unread: bool,
    pub(crate) last_read_at: Option<Timestamp>,
    pub(crate) done: bool,
    pub(crate) latest: Option<Latest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Thread {
    pub(crate) id: i64,
    pub(crate) user_id: i64,
    pub(crate) repo_id: i64,
    pub(crate) subject: Subject,
    pub(crate) following: Option<Following>,
    pub(crate) muted: bool,
    pub(crate) notice: Option<Notice>,
}

pub(crate) fn subject_key(user_id: i64, issue_id: i64) -> String {
    format!("{user_id}:{issue_id}")
}

pub(crate) type Threads = Rows<Thread>;

impl Entity for Thread {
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
        match self.subject {
            Subject::Issue { issue_id, .. } => vec![subject_key(self.user_id, issue_id)],
            Subject::Other { .. } => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cursor {
    pub(crate) next: i64,
}

pub(crate) type Cursors = Rows<Cursor>;

impl Entity for Cursor {
    fn id(&self) -> i64 {
        0
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    match deleted {
        Deleted::Repo(repo) => tx.table_mut::<Threads>().remove_in_repo(repo.id),
        Deleted::Account(account) => tx.table_mut::<Threads>().remove_children(account.id),
        Deleted::Team(_) | Deleted::Environment(_) | Deleted::Installation(_) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use hubdouble_model::{Account, AccountKind, node_id};
    use hubdouble_store::StoreBuilder;

    use super::*;

    fn user(id: i64) -> Account {
        Account {
            id,
            node_id: node_id::entity(node_id::USER, id),
            login: format!("user-{id}"),
            kind: AccountKind::User,
            name: None,
            email: None,
            company: None,
            blog: None,
            location: None,
            bio: None,
            twitter_username: None,
            description: None,
            site_admin: false,
            verified_email: true,
            sso_enforced: false,
            app_id: None,
            created_at: Timestamp::SEED,
            updated_at: Timestamp::SEED,
        }
    }

    #[test]
    fn a_deleted_user_takes_the_threads_of_that_user_and_leaves_the_others() -> Result<(), ApiError>
    {
        // Given two users who each have a thread on the same issue and one on a release
        let mut builder = StoreBuilder::new();
        builder.register_table::<Threads>();
        let store = builder.build();
        store.update(|tx| {
            for (id, user_id) in [(1, 100), (2, 101)] {
                tx.table_mut::<Threads>().insert(Thread {
                    id,
                    user_id,
                    repo_id: 10,
                    subject: Subject::Issue {
                        issue_id: 50,
                        number: 1,
                        pull: false,
                        title: "Fix the build".to_owned(),
                    },
                    following: None,
                    muted: false,
                    notice: None,
                })?;
                tx.table_mut::<Threads>().insert(Thread {
                    id: id + 2,
                    user_id,
                    repo_id: 11,
                    subject: Subject::Other {
                        kind: "Release".to_owned(),
                        title: "v1".to_owned(),
                        url: "https://api.github.com/repos/o/r/releases/1".to_owned(),
                        latest_comment_url: "https://api.github.com/repos/o/r/releases/1"
                            .to_owned(),
                    },
                    following: None,
                    muted: false,
                    notice: None,
                })?;
            }
            Ok(())
        })?;

        // When the first user is deleted
        store.update(|tx| forget(tx, &Deleted::Account(Arc::new(user(100)))))?;

        // Then only the threads of the second user are left, and the issue holds no thread
        // of the first
        store.update(|tx| {
            let left: Vec<i64> = tx.table::<Threads>().iter().map(|t| t.id).collect();
            assert_eq!(left, [2, 4]);
            assert!(
                tx.table::<Threads>()
                    .by_key(&subject_key(100, 50))
                    .is_none()
            );
            Ok(())
        })
    }
}
