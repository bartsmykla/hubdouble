use hubdouble_api_gitdata::branch_rules::{self, diff_state, flag};
use hubdouble_api_pulls::{StateKind, review_dismissed};
use hubdouble_git::{Git, ObjectId, RefChange};
use hubdouble_model::{ApiError, Issue, IssueState, Pull, Review, ReviewState, Rule};
use hubdouble_store::{Deleted, Entity, Issues, Repos, Reviews, Rows, Tx, TxMut};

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
    let state = (live_base(tx, git, p)?, p.head.sha.parse()?);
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
        let on_base: Vec<_> = tx
            .table::<Issues>()
            .pulls_on_branch(change.repo_id, branch)
            .filter(|issue| issue.state == IssueState::Open && issue.repo_id == change.repo_id)
            .filter(|issue| {
                issue
                    .pull
                    .as_ref()
                    .is_some_and(|p| p.base.ref_name == branch)
            })
            .cloned()
            .collect();
        for issue in on_base {
            let head = pull(&issue)?.head.sha.parse()?;
            dismiss_stale(tx, git, &issue, change.sender, (new, head))?;
        }
        return Ok(());
    }
    let Some(issue) = change
        .name
        .strip_prefix("refs/pull/")
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(n, _)| n.parse().ok())
        .and_then(|n| tx.table::<Issues>().by_number(change.repo_id, n))
        .cloned()
    else {
        return Ok(());
    };
    let p = pull(&issue)?;
    if pull_head(&change.name).is_some() {
        let now = (live_base(tx, git, p)?, new);
        dismiss_stale(tx, git, &issue, change.sender, now)?;
    } else if change.name.ends_with("/merge") {
        let now = (live_base(tx, git, p)?, p.head.sha.parse()?);
        dismiss_stale(tx, git, &issue, change.sender, now)?;
    }
    Ok(())
}

fn pull(issue: &Issue) -> Result<&Pull, ApiError> {
    issue.pull.as_ref().ok_or_else(ApiError::not_found)
}

fn live_base(tx: &Tx, git: &Git, p: &Pull) -> Result<ObjectId, ApiError> {
    let tip = p.base.repo_id.and_then(|repo| {
        git.resolve_ref(tx, repo, &format!("refs/heads/{}", p.base.ref_name))
            .ok()
    });
    match tip {
        Some(tip) => Ok(tip),
        None => Ok(p.base.sha.parse()?),
    }
}

fn reviewed(p: &Pull, review: &Review) -> Result<ObjectId, ApiError> {
    Ok(review.commit_id.as_deref().unwrap_or(&p.head.sha).parse()?)
}

fn merge_base_advanced(
    tx: &TxMut<'_>,
    git: &Git,
    repo: i64,
    old_base: ObjectId,
    (base, head): (ObjectId, ObjectId),
) -> Result<bool, ApiError> {
    let (Some(old), Some(new)) = (
        git.compare(tx, repo, old_base, head)?.merge_base,
        git.compare(tx, repo, base, head)?.merge_base,
    ) else {
        return Ok(false);
    };
    Ok(git.compare(tx, repo, old, new)?.behind_by == 0)
}

fn dismiss_stale(
    tx: &mut TxMut<'_>,
    git: &Git,
    issue: &Issue,
    sender: i64,
    now: (ObjectId, ObjectId),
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
    let applies = branch_rules::rules(tx, None, repo, &p.base.ref_name, true)
        .into_iter()
        .any(dismisses);
    let approved: Vec<_> = tx
        .table::<Reviews>()
        .children(issue.id)
        .filter(|r| r.state == ReviewState::Approved)
        .cloned()
        .collect();
    if approved.is_empty() {
        return Ok(());
    }
    let repo_id = issue.repo_id;
    let current = if applies {
        Some(diff_state(tx, git, repo_id, now.0, now.1)?)
    } else {
        None
    };
    let at = git.now();
    for review in approved {
        let before = match tx.table::<Baselines>().get(review.id) {
            Some(baseline) => baseline.state,
            None => (p.base.sha.parse()?, reviewed(p, &review)?),
        };
        let kept = match &current {
            None => true,
            Some(current) => {
                diff_state(tx, git, repo_id, before.0, before.1)? == *current
                    || (before.1 == now.1 && merge_base_advanced(tx, git, repo_id, before.0, now)?)
            }
        };
        if kept {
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
    Ok(())
}
