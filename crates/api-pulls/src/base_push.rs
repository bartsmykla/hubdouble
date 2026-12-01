use std::collections::HashSet;

use hubdouble_git::{Ancestry, Git, ObjectId, RefChange};
use hubdouble_model::ApiError;
use hubdouble_store::Tx;

/// A push that moves a branch forward without a force. It reads the lowest commits that it
/// adds, those without an added parent, once, on the first question that needs them, and the
/// history of the old tip only as far as its questions need, once for all of them.
pub struct BasePush {
    repo: i64,
    old: ObjectId,
    new: ObjectId,
    lowest: Option<HashSet<ObjectId>>,
    history: Ancestry,
}

impl BasePush {
    /// The push that `change` makes, when it moves a branch from one commit to a later one.
    #[must_use]
    pub fn of(change: &RefChange) -> Option<BasePush> {
        match (change.old, change.new) {
            (Some(old), Some(new)) if !change.forced => Some(BasePush {
                repo: change.repo_id,
                old,
                new,
                lowest: None,
                history: Ancestry::new(change.repo_id, old),
            }),
            _ => None,
        }
    }

    /// Whether this push took a base tip of `repo` from `before` to `now`, where each pairs a
    /// base tip with the same head.
    #[must_use]
    pub fn moved(
        &self,
        repo: i64,
        before: (ObjectId, ObjectId),
        now: (ObjectId, ObjectId),
    ) -> bool {
        repo == self.repo && before == (self.old, now.1) && now.0 == self.new
    }

    /// Whether the merge base of `head` with the new tip is the one that it has with the old
    /// tip, so a diff from that merge base to `head` stays the same. It is so when `head`
    /// reaches none of the pushed commits and shares history with the old tip.
    ///
    /// # Errors
    ///
    /// A missing commit of the push or of `head`'s history.
    pub fn keeps_merge_base(
        &mut self,
        tx: &Tx,
        git: &Git,
        head: ObjectId,
    ) -> Result<bool, ApiError> {
        let lowest = match &mut self.lowest {
            Some(lowest) => lowest,
            None => self
                .lowest
                .insert(lowest_pushed(tx, git, self.repo, (self.old, self.new))?),
        };
        Ok(!git.reaches_any(tx, self.repo, head, lowest)?
            && self.history.shares_history(tx, git, head)?)
    }
}

fn lowest_pushed(
    tx: &Tx,
    git: &Git,
    repo: i64,
    (old, new): (ObjectId, ObjectId),
) -> Result<HashSet<ObjectId>, ApiError> {
    let pushed = git.exclusive_commits(tx, repo, new, &[old])?;
    let ids: HashSet<ObjectId> = pushed.iter().map(|(id, _)| *id).collect();
    Ok(pushed
        .iter()
        .filter(|(_, commit)| !commit.parents.iter().any(|p| ids.contains(p)))
        .map(|(id, _)| *id)
        .collect())
}
