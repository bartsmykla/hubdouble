use std::sync::Arc;

use hubdouble_git::{Comparison, Git, GitError, ObjectId, RefChange};
use hubdouble_model::{ApiError, Issue, IssueState, Pull, PullRef};
use hubdouble_store::{Entity, Issues, Repos, Rows, Tx, TxMut};

use crate::events;
use crate::timeline::{self, StateKind};

pub(crate) type PullBases = Rows<PullBase>;

#[derive(Clone)]
pub(crate) struct PullBase {
    issue_id: i64,
    oid: ObjectId,
}

impl Entity for PullBase {
    fn id(&self) -> i64 {
        self.issue_id
    }
}

pub(crate) type HeldPushes = Rows<HeldPush>;

#[derive(Clone)]
pub(crate) struct HeldPush {
    issue_id: i64,
    sender: i64,
    tip: Option<ObjectId>,
    counted: Option<i64>,
}

impl Entity for HeldPush {
    fn id(&self) -> i64 {
        self.issue_id
    }
}

pub(crate) fn pull(issue: &Issue) -> Result<&Pull, ApiError> {
    issue.pull.as_ref().ok_or_else(ApiError::not_found)
}

pub(crate) fn pull_mut(issue: &mut Issue) -> Result<&mut Pull, ApiError> {
    issue.pull.as_mut().ok_or_else(ApiError::not_found)
}

pub(crate) fn numbered(tx: &Tx, repo_id: i64, number: i64) -> Result<&Arc<Issue>, ApiError> {
    tx.table::<Issues>()
        .by_number(repo_id, number)
        .filter(|issue| issue.pull.is_some())
        .ok_or_else(ApiError::not_found)
}

pub(crate) fn branch(git: &Git, tx: &Tx, repo: i64, name: &str) -> Result<ObjectId, GitError> {
    git.resolve_ref(tx, repo, &format!("refs/heads/{name}"))
}

/// The base that the diff of the pull request in `issue` starts from: the base tip at the merge
/// for a merged pull request, the live tip of the base branch for an open one, and the stored
/// base otherwise or when the base branch is gone.
///
/// # Errors
///
/// `NotFound` when `issue` is no pull request, or a git error while it reads the base branch.
pub fn diff_base(git: &Git, tx: &Tx, issue: &Issue) -> Result<ObjectId, ApiError> {
    let p = pull(issue)?;
    if let Some(base) = tx.table::<PullBases>().get(issue.id) {
        return Ok(base.oid);
    }
    if issue.state == IssueState::Open
        && let Some(tip) = live_tip(git, tx, &p.base)?
    {
        return Ok(tip);
    }
    Ok(p.base.sha.parse()?)
}

pub(crate) fn compare(git: &Git, tx: &Tx, issue: &Issue) -> Result<Comparison, ApiError> {
    let p = pull(issue)?;
    Ok(git.compare(
        tx,
        issue.repo_id,
        diff_base(git, tx, issue)?,
        p.head.sha.parse()?,
    )?)
}

pub(crate) fn commit_node(
    git: &Git,
    tx: &Tx,
    repo_id: i64,
    id: ObjectId,
) -> Result<hubdouble_git::CommitNode, GitError> {
    let hubdouble_git::ObjectData::Commit(commit) = git.object(tx, repo_id, id)?.data else {
        return Err(GitError::WrongKind);
    };
    Ok(hubdouble_git::CommitNode {
        repo_id,
        id,
        commit,
    })
}

pub(crate) fn test_merge(
    git: &Git,
    tx: &Tx,
    (repo, author): (i64, i64),
    p: &mut Pull,
    (base, head): (ObjectId, ObjectId),
) -> Result<(), ApiError> {
    let merge = git.test_merge(tx, repo, author, base, head)?;
    p.rebaseable = match merge {
        Some(merged) => Some(crate::merging::rebaseable(
            tx,
            git,
            (repo, author),
            (base, head),
            merged,
        )?),
        None => Some(false),
    };
    p.mergeable = Some(merge.is_some());
    p.merge_commit_sha = merge.map(|id| id.to_string());
    Ok(())
}

/// Points `refs/pull/{n}/head` at the pull request's head and, while it is open,
/// `refs/pull/{n}/merge` at its test merge commit, as GitHub keeps them. A pull request with
/// a conflict keeps its last merge ref, and a closed one loses it. Call it after the store
/// holds `issue`.
///
/// # Errors
///
/// A git error while it moves the refs.
pub fn sync_refs(tx: &mut TxMut<'_>, git: &Git, issue: &Issue) -> Result<(), ApiError> {
    sync_refs_by(tx, git, issue, issue.user_id)
}

pub(crate) fn base_changed(
    tx: &mut TxMut<'_>,
    git: &Git,
    issue: &Issue,
    sender: i64,
) -> Result<(), ApiError> {
    let head = format!("refs/pull/{}/head", issue.number);
    Ok(git.announce(tx, issue.repo_id, sender, &head)?)
}

pub(crate) fn sync_reopened(
    tx: &mut TxMut<'_>,
    git: &Git,
    issue: &Issue,
    sender: i64,
) -> Result<(), ApiError> {
    let held = tx.table_mut::<HeldPushes>().remove(issue.id);
    let pusher = held.as_ref().map_or(sender, |held| held.sender);
    let p = pull(issue)?;
    let new: ObjectId = p.head.sha.parse()?;
    let old = git
        .resolve_ref(
            tx,
            issue.repo_id,
            &format!("refs/pull/{}/head", issue.number),
        )
        .ok()
        .filter(|&old| old != new);
    if let Some(pusher) = held.as_ref().and_then(|held| held.counted) {
        let order = crate::reviewing::next_order(tx)?;
        crate::reviewing::record_push(tx, issue.id, Some((pusher, order)))?;
    } else if let (None, Some(old), Some(head_repo)) = (&held, old, p.head.repo_id) {
        let push = RefChange {
            repo_id: head_repo,
            sender,
            name: format!("refs/heads/{}", p.head.ref_name),
            old: Some(old),
            new: Some(new),
            forced: false,
        };
        crate::reviewing::pushed(tx, git, issue, &push)?;
    }
    if old.is_none() {
        sync_refs(tx, git, issue)?;
        return base_changed(tx, git, issue, sender);
    }
    sync_refs_by(tx, git, issue, pusher)
}

pub(crate) fn sync_refs_by(
    tx: &mut TxMut<'_>,
    git: &Git,
    issue: &Issue,
    sender: i64,
) -> Result<(), ApiError> {
    crate::merge_state::record(tx, git, issue)?;
    let p = pull(issue)?;
    let repo = issue.repo_id;
    let head = format!("refs/pull/{}/head", issue.number);
    set_ref(tx, git, (repo, sender), &head, Some(p.head.sha.parse()?))?;
    let merge = match (issue.state, &p.merge_commit_sha) {
        (IssueState::Open, None) => return Ok(()),
        (IssueState::Open, Some(sha)) => Some(sha.parse()?),
        (IssueState::Closed, _) => None,
    };
    let name = format!("refs/pull/{}/merge", issue.number);
    set_ref(tx, git, (repo, sender), &name, merge)?;
    Ok(())
}

fn set_ref(
    tx: &mut TxMut<'_>,
    git: &Git,
    (repo, sender): (i64, i64),
    name: &str,
    new: Option<ObjectId>,
) -> Result<(), GitError> {
    let old = match git.resolve_ref(tx, repo, name) {
        Ok(id) => Some(id),
        Err(GitError::NotFound) => None,
        Err(other) => return Err(other),
    };
    if old == new {
        return Ok(());
    }
    git.update_ref(tx, repo, sender, name, old, new, true)
}

pub(crate) fn ref_updated(
    tx: &mut TxMut<'_>,
    git: &Git,
    change: &RefChange,
) -> Result<(), ApiError> {
    let Some(name) = change.name.strip_prefix("refs/heads/") else {
        return Ok(());
    };
    crate::association::pushed(tx, git, change)?;
    hold(tx, git, change, name)?;
    branch_moved(tx, git, change, name, None)
}

fn hold(tx: &mut TxMut<'_>, git: &Git, change: &RefChange, name: &str) -> Result<(), ApiError> {
    let held: Vec<_> =
        tx.table::<Issues>()
            .pulls_with_head_repo(change.repo_id)
            .filter(|issue| {
                issue.pull.as_ref().is_some_and(|p| {
                    p.head.repo_id == Some(change.repo_id) && p.head.ref_name == name
                })
            })
            .filter(|issue| match issue.state {
                IssueState::Open => !kept(tx, issue, None),
                IssueState::Closed => issue.pull.as_ref().is_some_and(|p| p.merged_at.is_none()),
            })
            .cloned()
            .collect();
    for issue in held {
        let previous = tx.table::<HeldPushes>().get(issue.id).cloned();
        let tip = previous.as_ref().and_then(|held| held.tip);
        let push = RefChange {
            old: change.old.or(tip).or(pull(&issue)?.head.sha.parse().ok()),
            ..change.clone()
        };
        let counted = if crate::reviewing::counts_as_push(tx, git, &issue, &push)? {
            Some(change.sender)
        } else {
            previous.as_ref().and_then(|held| held.counted)
        };
        tx.table_mut::<HeldPushes>().replace(HeldPush {
            issue_id: issue.id,
            sender: change.sender,
            tip: change.new.or(tip),
            counted,
        })?;
    }
    Ok(())
}

/// Moves each open pull request of `repo_id`, just unarchived, to the tip of its head branch,
/// as the pushes to that branch while the repository was archived would have: with the same
/// refs, timeline events and `synchronize` webhooks, by the sender of the last of those pushes,
/// or by `sender` when none is known. Its move of `refs/pull/{n}/head` from the head that the
/// pull request held lets the ref subscribers check its review threads and approvals.
///
/// # Errors
///
/// A git error while it reads the branches or moves the refs.
pub fn unarchived(
    tx: &mut TxMut<'_>,
    git: &Git,
    repo_id: i64,
    sender: i64,
) -> Result<(), ApiError> {
    let open: Vec<_> = tx
        .table::<Issues>()
        .in_repo(repo_id)
        .filter(|issue| issue.state == IssueState::Open && issue.pull.is_some())
        .cloned()
        .collect();
    for issue in open {
        let p = pull(&issue)?;
        let Some(head_repo) = p.head.repo_id else {
            continue;
        };
        let held = tx.table_mut::<HeldPushes>().remove(issue.id);
        let stored: ObjectId = p.head.sha.parse()?;
        let new = live_tip(git, tx, &p.head)?;
        let replayed = RefChange {
            repo_id: head_repo,
            sender: held.as_ref().map_or(sender, |h| h.sender),
            name: format!("refs/heads/{}", p.head.ref_name),
            old: (!head_deleted(tx, issue.id)).then_some(stored),
            new,
            forced: new.is_some_and(|new| {
                !matches!(git.is_ancestor(tx, head_repo, stored, new), Ok(true))
            }),
        };
        let before = crate::reviewing::recorded_push(tx, issue.id);
        if replayed.old != new {
            branch_moved(tx, git, &replayed, &p.head.ref_name, Some(issue.id))?;
        }
        if let Some(held) = held {
            let counted = match held.counted {
                Some(pusher) => Some((pusher, crate::reviewing::next_order(tx)?)),
                None => None,
            };
            crate::reviewing::record_push(tx, issue.id, counted.or(before))?;
        }
    }
    Ok(())
}

fn branch_moved(
    tx: &mut TxMut<'_>,
    git: &Git,
    change: &RefChange,
    name: &str,
    only: Option<i64>,
) -> Result<(), ApiError> {
    if change.new.is_none() {
        return deleted(tx, git, change, name, only);
    }
    if change.old.is_none() {
        restored(tx, git, change, name, only)?;
    }
    let affected: Vec<_> = tx
        .table::<Issues>()
        .pulls_on_branch(change.repo_id, name)
        .filter(|issue| issue.state == IssueState::Open && kept(tx, issue, only))
        .cloned()
        .collect();
    let mut memo = crate::merge_state::PushMemo::of(change);
    for issue in affected {
        update_refs(tx, git, change, name, &issue, &mut memo)?;
    }
    Ok(())
}

fn deleted(
    tx: &mut TxMut<'_>,
    git: &Git,
    change: &RefChange,
    name: &str,
    only: Option<i64>,
) -> Result<(), ApiError> {
    let now = git.now();
    let who = (change.sender, None);
    let on_branch: Vec<_> = tx
        .table::<Issues>()
        .pulls_on_branch(change.repo_id, name)
        .filter(|issue| kept(tx, issue, only))
        .cloned()
        .collect();
    for issue in on_branch {
        let mut issue = Issue::clone(&issue);
        let open = issue.state == IssueState::Open;
        let p = pull_mut(&mut issue)?;
        let head = p.head.repo_id == Some(change.repo_id) && p.head.ref_name == name;
        if !head && !open {
            continue;
        }
        if open && head {
            p.mergeable = None;
        } else if open {
            p.mergeable = Some(false);
            p.merge_commit_sha = None;
        }
        issue.updated_at = now;
        if head {
            tx.table_mut::<Issues>().replace(issue.clone())?;
            timeline::record(tx, &issue, who, StateKind::HeadRefDeleted)?;
            continue;
        }
        issue.state = IssueState::Closed;
        issue.closed_at = Some(now);
        issue.closed_by = Some(change.sender);
        tx.table_mut::<Issues>().replace(issue.clone())?;
        sync_refs(tx, git, &issue)?;
        timeline::record(tx, &issue, who, StateKind::BaseRefDeleted)?;
        timeline::record(tx, &issue, who, StateKind::Closed)?;
        events::emit(
            tx,
            git,
            &issue,
            change.sender,
            "closed",
            serde_json::json!({}),
        )?;
    }
    Ok(())
}

fn restored(
    tx: &mut TxMut<'_>,
    git: &Git,
    change: &RefChange,
    name: &str,
    only: Option<i64>,
) -> Result<(), ApiError> {
    let heads: Vec<_> =
        tx.table::<Issues>()
            .pulls_with_head_repo(change.repo_id)
            .filter(|issue| {
                issue.pull.as_ref().is_some_and(|p| {
                    p.head.repo_id == Some(change.repo_id) && p.head.ref_name == name
                })
            })
            .filter(|issue| kept(tx, issue, only) && head_deleted(tx, issue.id))
            .cloned()
            .collect();
    for issue in heads {
        let mut issue = Issue::clone(&issue);
        issue.updated_at = git.now();
        tx.table_mut::<Issues>().replace(issue.clone())?;
        timeline::record(
            tx,
            &issue,
            (change.sender, None),
            StateKind::HeadRefRestored,
        )?;
    }
    Ok(())
}

fn kept(tx: &Tx, pull: &Issue, only: Option<i64>) -> bool {
    only.is_none_or(|id| id == pull.id)
        && tx
            .table::<Repos>()
            .get(pull.repo_id)
            .is_some_and(|repo| !repo.archived)
}

fn head_deleted(tx: &Tx, issue_id: i64) -> bool {
    tx.table::<timeline::StateEvents>()
        .children(issue_id)
        .rev()
        .find_map(|e| match e.kind {
            StateKind::HeadRefDeleted => Some(true),
            StateKind::HeadRefRestored => Some(false),
            _ => None,
        })
        .unwrap_or(false)
}

fn update_refs(
    tx: &mut TxMut<'_>,
    git: &Git,
    change: &RefChange,
    name: &str,
    issue: &Arc<Issue>,
    memo: &mut crate::merge_state::PushMemo,
) -> Result<(), ApiError> {
    let mut issue = Issue::clone(issue);
    let repo_id = issue.repo_id;
    let Some(p) = issue.pull.as_mut() else {
        return Ok(());
    };
    let head_changed = p.head.repo_id == Some(change.repo_id) && p.head.ref_name == name;
    let base_changed = repo_id == change.repo_id && p.base.ref_name == name;
    let old_base = p.base.sha.parse()?;
    let old_mergeable = p.mergeable;
    let moved = head_changed && change.new.is_some_and(|id| p.head.sha != id.to_string());
    let old_head = p.head.sha.parse::<ObjectId>().ok().filter(|_| moved);
    if let Some(id) = change.new.filter(|_| moved) {
        p.head.sha = id.to_string();
    }
    let base = live_tip(git, tx, &p.base)?;
    let head = live_tip(git, tx, &p.head)?;
    let now = git.now();
    let mut stale = false;
    let closes = if let (Some(base), Some(head)) = (base, head) {
        let reaches = memo.is_ancestor(tx, git, repo_id, (head, base))?;
        if reaches {
            p.merged_at = Some(now);
            p.merge_commit_sha = Some(base.to_string());
            p.merged_by = Some(change.sender);
            p.mergeable = None;
            let comparison_base = if base_changed {
                change.old.unwrap_or(old_base)
            } else {
                change
                    .old
                    .and_then(|old_head| git.merge_base(tx, repo_id, base, old_head).ok()?)
                    .unwrap_or(old_base)
            };
            tx.table_mut::<PullBases>().replace(PullBase {
                issue_id: issue.id,
                oid: comparison_base,
            })?;
        } else if moved || (head_changed && change.old.is_none()) {
            p.base.sha = base.to_string();
            p.mergeable = None;
            stale = true;
        }
        reaches
    } else {
        p.mergeable = None;
        false
    };
    if !closes && !moved && !stale && p.mergeable == old_mergeable {
        return crate::merge_state::record_with(tx, git, &issue, memo);
    }
    if closes {
        issue.state = IssueState::Closed;
        issue.closed_at = Some(now);
        issue.closed_by = Some(change.sender);
        crate::association::add(tx, repo_id, [issue.user_id])?;
    }
    if closes || head_changed {
        issue.updated_at = now;
    }
    tx.table_mut::<Issues>().replace(issue.clone())?;
    if moved {
        synchronized(tx, git, &issue, change, old_head)?;
    }
    sync_refs_by(tx, git, &issue, change.sender)?;
    if stale {
        crate::mergeability::start(tx, git, &issue, change.sender)?;
    }
    if closes {
        events::emit(
            tx,
            git,
            &issue,
            change.sender,
            "closed",
            serde_json::json!({}),
        )?;
    }
    Ok(())
}

fn synchronized(
    tx: &mut TxMut<'_>,
    git: &Git,
    issue: &Issue,
    change: &RefChange,
    old_head: Option<ObjectId>,
) -> Result<(), ApiError> {
    let Some(after) = change.new else {
        return Ok(());
    };
    let push = RefChange {
        old: change.old.or(old_head),
        ..change.clone()
    };
    crate::reviewing::pushed(tx, git, issue, &push)?;
    if let Some(old_head) = old_head
        && git
            .is_ancestor(tx, issue.repo_id, old_head, after)
            .is_ok_and(|reaches| !reaches)
    {
        let kind = StateKind::HeadRefForcePushed {
            commit: after.to_string(),
            repo_id: issue.pull.as_ref().and_then(|p| p.head.repo_id),
        };
        timeline::record_at(tx, issue, (change.sender, None), kind, issue.updated_at)?;
    }
    let before = change.old.unwrap_or(ObjectId::NULL);
    events::emit(
        tx,
        git,
        issue,
        change.sender,
        "synchronize",
        serde_json::json!({"before": before, "after": after}),
    )
}

pub(crate) fn merged_as(
    tx: &mut TxMut<'_>,
    git: &Git,
    issue_id: i64,
    commit: ObjectId,
    sender: i64,
) -> Result<(), ApiError> {
    let mut issue = Issue::clone(
        tx.table::<Issues>()
            .get(issue_id)
            .ok_or_else(ApiError::not_found)?,
    );
    let now = git.now();
    let oid = diff_base(git, tx, &issue)?;
    let p = pull_mut(&mut issue)?;
    p.merged_at = Some(now);
    p.merge_commit_sha = Some(commit.to_string());
    p.merged_by = Some(sender);
    p.mergeable = None;
    issue.state = IssueState::Closed;
    issue.closed_at = Some(now);
    issue.closed_by = Some(sender);
    issue.updated_at = now;
    tx.table_mut::<PullBases>().replace(PullBase {
        issue_id: issue.id,
        oid,
    })?;
    crate::association::add(tx, issue.repo_id, [issue.user_id])?;
    tx.table_mut::<Issues>().replace(issue.clone())?;
    sync_refs(tx, git, &issue)
}

pub(crate) fn emit_closed(
    tx: &mut TxMut<'_>,
    git: &Git,
    issue_id: i64,
    sender: i64,
) -> Result<(), ApiError> {
    let issue = tx
        .table::<Issues>()
        .get(issue_id)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    events::emit(tx, git, &issue, sender, "closed", serde_json::json!({}))
}

pub(crate) fn live_tip(git: &Git, tx: &Tx, r: &PullRef) -> Result<Option<ObjectId>, GitError> {
    let Some(repo) = r.repo_id else {
        return Ok(None);
    };
    match branch(git, tx, repo, &r.ref_name) {
        Ok(id) => Ok(Some(id)),
        Err(GitError::NotFound) => Ok(None),
        Err(other) => Err(other),
    }
}
