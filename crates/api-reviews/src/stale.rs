use hubdouble_api_gitdata::branch_rules::{self, diff_state, flag};
use hubdouble_api_pulls::{StateKind, diff_base, merge_base_changed, review_dismissed};
use hubdouble_git::{Git, ObjectId, RefChange};
use hubdouble_model::{ApiError, Issue, IssueState, Pull, Review, ReviewState, Rule};
use hubdouble_store::{Deleted, Entity, Issues, Repos, Reviews, Rows, TxMut};

use crate::anchors::pull_head;
use crate::events;

pub(crate) type Baselines = Rows<Baseline>;

#[derive(Clone)]
pub(crate) struct Baseline {
    review_id: i64,
    state: (ObjectId, ObjectId),
}

impl Entity for Baseline {
    fn id(&self) -> i64 {
        self.review_id
    }
}

fn dismisses(rule: &Rule) -> bool {
    rule.rule_type == "pull_request" && flag(rule, "dismiss_stale_reviews_on_push")
}

fn asks_last_push(rule: &Rule) -> bool {
    rule.rule_type == "pull_request" && flag(rule, "require_last_push_approval")
}

pub(crate) fn approved(
    tx: &mut TxMut<'_>,
    git: &Git,
    issue: &Issue,
    review: &Review,
) -> Result<(), ApiError> {
    let Some(p) = issue.pull.as_ref() else {
        return Ok(());
    };
    if review.state != ReviewState::Approved {
        return Ok(());
    }
    let state = (diff_base(git, tx, issue)?, p.head.sha.parse()?);
    tx.table_mut::<Baselines>().replace(Baseline {
        review_id: review.id,
        state,
    })?;
    Ok(())
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    let Deleted::Repo(repo) = deleted else {
        return Ok(());
    };
    let reviews: Vec<i64> = tx
        .table::<Reviews>()
        .in_repo(repo.id)
        .map(|r| r.id)
        .collect();
    tx.table_mut::<Baselines>().remove_all(reviews);
    Ok(())
}

pub(crate) fn ref_changed(
    tx: &mut TxMut<'_>,
    git: &Git,
    change: &RefChange,
) -> Result<(), ApiError> {
    let Some(new) = change.new else {
        return Ok(());
    };
    if let Some(branch) = change.name.strip_prefix("refs/heads/") {
        let reviews = tx.table::<Reviews>();
        let on_base: Vec<_> = tx
            .table::<Issues>()
            .in_repo(change.repo_id)
            .filter(|issue| issue.state == IssueState::Open)
            .filter(|issue| {
                issue
                    .pull
                    .as_ref()
                    .is_some_and(|p| p.base.ref_name == branch)
            })
            .filter(|issue| {
                reviews
                    .children(issue.id)
                    .any(|r| r.state == ReviewState::Approved)
            })
            .cloned()
            .collect();
        for issue in on_base {
            let head = pull(&issue)?.head.sha.parse()?;
            dismiss_stale(tx, git, &issue, change.sender, (new, head), true)?;
        }
        return Ok(());
    }
    let Some(issue) = pull_head(&change.name)
        .and_then(|n| tx.table::<Issues>().by_number(change.repo_id, n))
        .cloned()
    else {
        return Ok(());
    };
    let now = (diff_base(git, tx, &issue)?, new);
    let base_moved = change.old == Some(new);
    dismiss_stale(tx, git, &issue, change.sender, now, base_moved)
}

fn pull(issue: &Issue) -> Result<&Pull, ApiError> {
    issue.pull.as_ref().ok_or_else(ApiError::not_found)
}

fn reviewed(p: &Pull, review: &Review) -> Result<ObjectId, ApiError> {
    Ok(review.commit_id.as_deref().unwrap_or(&p.head.sha).parse()?)
}

fn merge_base_advanced_without_change(
    tx: &TxMut<'_>,
    git: &Git,
    repo: i64,
    (old_base, old_head): (ObjectId, ObjectId),
    (base, head): (ObjectId, ObjectId),
) -> Result<bool, ApiError> {
    let (before, after) = (
        git.compare(tx, repo, old_base, old_head)?,
        git.compare(tx, repo, base, head)?,
    );
    let (Some(old), Some(new)) = (before.merge_base, after.merge_base) else {
        return Ok(false);
    };
    if git.compare(tx, repo, old, new)?.behind_by != 0
        || !git.is_ancestor(tx, repo, new, old_head)?
    {
        return Ok(false);
    }
    let advanced = git.commit_files(tx, repo, Some(old), new)?;
    let touched = |path: &str| {
        advanced
            .iter()
            .any(|f| f.path == path || f.previous_path.as_deref() == Some(path))
    };
    Ok(after.files.iter().all(|file| {
        !touched(&file.path)
            && file.previous_path.as_deref().is_none_or(|p| !touched(p))
            && before.files.contains(file)
    }))
}

fn dismiss_stale(
    tx: &mut TxMut<'_>,
    git: &Git,
    issue: &Issue,
    sender: i64,
    now: (ObjectId, ObjectId),
    base_moved: bool,
) -> Result<(), ApiError> {
    let Some(p) = issue.pull.as_ref() else {
        return Ok(());
    };
    if issue.state != IssueState::Open {
        return Ok(());
    }
    let Some(repo) = p
        .base
        .repo_id
        .and_then(|id| tx.table::<Repos>().get(id))
        .filter(|repo| !repo.archived)
    else {
        return Ok(());
    };
    let approved: Vec<_> = tx
        .table::<Reviews>()
        .children(issue.id)
        .filter(|r| r.state == ReviewState::Approved)
        .cloned()
        .collect();
    if approved.is_empty() {
        return Ok(());
    }
    let (applies, asks) = {
        let rules = branch_rules::rules(tx, None, repo, &p.base.ref_name, true);
        (
            rules.iter().any(|rule| dismisses(rule)),
            rules.iter().any(|rule| asks_last_push(rule)),
        )
    };
    let repo_id = issue.repo_id;
    let mut live = None;
    let at = git.now();
    let mut fresh = false;
    for review in approved {
        let before = match tx.table::<Baselines>().get(review.id) {
            Some(baseline) => baseline.state,
            None => (p.base.sha.parse()?, reviewed(p, &review)?),
        };
        let moved = base_moved || before.0 != now.0;
        let kept = if applies || (asks && moved) {
            let current = if let Some(current) = live {
                current
            } else {
                let current = diff_state(tx, git, repo_id, now.0, now.1)?;
                live = Some(current);
                current
            };
            let old = diff_state(tx, git, repo_id, before.0, before.1)?;
            old == current
                || (old.1 == current.1
                    && merge_base_advanced_without_change(tx, git, repo_id, before, now)?)
        } else {
            true
        };
        fresh |= asks && moved && !kept;
        if kept || !applies {
            if before != now {
                tx.table_mut::<Baselines>().replace(Baseline {
                    review_id: review.id,
                    state: now,
                })?;
            }
            continue;
        }
        tx.table_mut::<Baselines>().remove(review.id);
        let mut dismissed = (*review).clone();
        dismissed.state = ReviewState::Dismissed;
        tx.table_mut::<Reviews>()
            .replace(dismissed.clone())
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let kind = StateKind::ReviewDismissed {
            review_id: review.id,
            state: "approved",
            message: None,
            commit: Some(p.head.sha.clone()),
        };
        review_dismissed(tx, issue, (sender, None), kind, at)?;
        events::review(tx, issue, sender, &dismissed, "dismissed", None)?;
    }
    if fresh {
        merge_base_changed(tx, issue)?;
    }
    Ok(())
}
