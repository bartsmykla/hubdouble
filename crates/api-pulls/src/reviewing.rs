use std::collections::BTreeMap;

use hubdouble_api_gitdata::branch_rules::{self, Before, MergeMethod, Via, flag, parameter};
use hubdouble_api_gitdata::codeowners;
use hubdouble_auth::Actor;
use hubdouble_git::{Git, ObjectId, RefChange};
use hubdouble_model::{
    AccountKind, ApiError, Issue, Pull, Repo, RepoRole, ReviewState, Rule, Team,
};
use hubdouble_store::{Accounts, Entity, Repos, ReviewThreads, Reviews, Rows, Tx, TxMut};
use serde_json::Value;

pub(crate) type LastPushes = Rows<LastPush>;

#[derive(Clone)]
pub(crate) struct LastPush {
    issue_id: i64,
    pusher: i64,
    order: u64,
}

impl Entity for LastPush {
    fn id(&self) -> i64 {
        self.issue_id
    }
}

pub(crate) type ReviewOrders = Rows<ReviewOrder>;

#[derive(Clone)]
pub(crate) struct ReviewOrder {
    id: i64,
    order: u64,
}

impl Entity for ReviewOrder {
    fn id(&self) -> i64 {
        self.id
    }
}

const LAST_HANDED_OUT: i64 = 0;

pub(crate) fn next_order(tx: &mut TxMut<'_>) -> Result<u64, ApiError> {
    let order = order_of(tx, LAST_HANDED_OUT) + 1;
    tx.table_mut::<ReviewOrders>().replace(ReviewOrder {
        id: LAST_HANDED_OUT,
        order,
    })?;
    Ok(order)
}

fn order_of(tx: &Tx, id: i64) -> u64 {
    tx.table::<ReviewOrders>().get(id).map_or(0, |o| o.order)
}

pub(crate) fn recorded_push(tx: &Tx, issue_id: i64) -> Option<(i64, u64)> {
    tx.table::<LastPushes>()
        .get(issue_id)
        .map(|p| (p.pusher, p.order))
}

pub(crate) fn record_push(
    tx: &mut TxMut<'_>,
    issue_id: i64,
    push: Option<(i64, u64)>,
) -> Result<(), ApiError> {
    match push {
        Some((pusher, order)) => {
            tx.table_mut::<LastPushes>().replace(LastPush {
                issue_id,
                pusher,
                order,
            })?;
        }
        None => {
            tx.table_mut::<LastPushes>().remove(issue_id);
        }
    }
    Ok(())
}

/// Records that the review `review_id` was submitted now, after every push and submission
/// recorded before it, for the approval of the last push.
///
/// # Errors
///
/// A store error.
pub fn review_submitted(tx: &mut TxMut<'_>, review_id: i64) -> Result<(), ApiError> {
    let order = next_order(tx)?;
    tx.table_mut::<ReviewOrders>().replace(ReviewOrder {
        id: review_id,
        order,
    })?;
    Ok(())
}

pub(crate) fn forget_reviews(tx: &mut TxMut<'_>, reviews: &[i64]) {
    tx.table_mut::<ReviewOrders>()
        .remove_all(reviews.iter().copied());
}

/// Records that the merge base of `issue` changed and brought new changes, so the approval of
/// the last push needs an approval submitted after now. The last pusher stays the same.
///
/// # Errors
///
/// A store error.
pub fn merge_base_changed(tx: &mut TxMut<'_>, issue: &Issue) -> Result<(), ApiError> {
    let (pusher, _) = last_push(tx, issue);
    let order = next_order(tx)?;
    record_push(tx, issue.id, Some((pusher, order)))
}

fn last_push(tx: &Tx, issue: &Issue) -> (i64, u64) {
    tx.table::<LastPushes>()
        .get(issue.id)
        .map_or((issue.user_id, 0), |p| (p.pusher, p.order))
}

fn base_repo<'t>(tx: &'t Tx, p: &Pull) -> Option<&'t Repo> {
    tx.table::<Repos>().get(p.base.repo_id?).map(AsRef::as_ref)
}

pub(crate) fn counts_as_push(
    tx: &Tx,
    git: &Git,
    issue: &Issue,
    change: &RefChange,
) -> Result<bool, ApiError> {
    let (Some(p), Some(new)) = (issue.pull.as_ref(), change.new) else {
        return Ok(false);
    };
    let Some(old) = change.old else {
        return Ok(true);
    };
    let base = match crate::state::live_tip(git, tx, &p.base)? {
        Some(tip) => tip,
        None => p.base.sha.parse()?,
    };
    let repo = issue.repo_id;
    let commit = |id| crate::state::commit_node(git, tx, repo, id).map(|c| c.commit);
    let from = git.merge_base(tx, repo, base, old)?;
    let to = git.merge_base(tx, repo, base, new)?;
    let pushed = commit(new)?;
    let kept = match (from, to) {
        _ if from == to => commit(old)?.tree == pushed.tree,
        (Some(from), Some(to)) => {
            let merge_of_both = matches!(
                pushed.parents[..],
                [a, b] if (a, b) == (old, to) || (a, b) == (to, old)
            );
            let mut kept = false;
            for sides in [[old, to], [to, old]] {
                if merge_of_both && pushed.parents != sides {
                    continue;
                }
                if git.merged_tree(tx, repo, from, sides[0], sides[1])? == Some(pushed.tree) {
                    kept = true;
                    break;
                }
            }
            kept
        }
        _ => false,
    };
    Ok(!kept)
}

pub(crate) fn pushed(
    tx: &mut TxMut<'_>,
    git: &Git,
    issue: &Issue,
    change: &RefChange,
) -> Result<(), ApiError> {
    if !counts_as_push(tx, git, issue, change)? {
        return Ok(());
    }
    let order = next_order(tx)?;
    tx.table_mut::<LastPushes>().replace(LastPush {
        issue_id: issue.id,
        pusher: change.sender,
        order,
    })?;
    Ok(())
}

#[derive(Default)]
struct Asks {
    approvals: usize,
    last_push: bool,
    threads: bool,
    code_owners: bool,
}

impl Asks {
    fn of(rules: &[&Rule]) -> Asks {
        let mut asks = Asks::default();
        for rule in rules.iter().filter(|r| r.rule_type == "pull_request") {
            let count = parameter(rule, "required_approving_review_count")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0);
            asks.approvals = asks.approvals.max(count);
            asks.last_push |= flag(rule, "require_last_push_approval");
            asks.threads |= flag(rule, "required_review_thread_resolution");
            asks.code_owners |= flag(rule, "require_code_owner_review");
        }
        asks
    }

    fn any(&self) -> bool {
        self.approvals > 0 || self.last_push || self.code_owners
    }
}

struct Tally {
    approvals: usize,
    changes: usize,
    approved_since_push: bool,
    approvers: Vec<i64>,
}

fn writes(tx: &Tx, repo: &Repo, user: i64) -> bool {
    hubdouble_auth::repo_role(tx, user, repo) >= Some(RepoRole::Write)
}

pub(crate) fn team_of<'t>(tx: &'t Tx, repo: &Repo, name: &str) -> Option<&'t Team> {
    let (org, slug) = name.split_once('/')?;
    codeowners::owning_team(tx, repo, org, slug)
}

pub(crate) fn owner_users(tx: &Tx, repo: &Repo, owner: &str) -> Vec<i64> {
    let accounts = tx.table::<Accounts>();
    let users: Vec<i64> = match owner.strip_prefix('@') {
        Some(name) if name.contains('/') => team_of(tx, repo, name)
            .map_or_default(|t| t.members.iter().map(|m| m.user_id).collect()),
        Some(login) => accounts
            .by_login(login)
            .filter(|a| a.kind != AccountKind::Organization)
            .map_or_default(|a| vec![a.id]),
        None => accounts
            .iter()
            .filter(|a| {
                a.email
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case(owner))
            })
            .map(|a| a.id)
            .collect(),
    };
    users.into_iter().filter(|&u| writes(tx, repo, u)).collect()
}

fn valid_owner(tx: &Tx, repo: &Repo, owner: &str) -> bool {
    match owner.strip_prefix('@') {
        Some(name) if name.contains('/') => team_of(tx, repo, name).is_some(),
        _ => !owner_users(tx, repo, owner).is_empty(),
    }
}

fn unmet_owners(tx: &Tx, issue: &Issue, repo: &Repo, approvers: &[i64]) -> Vec<Vec<String>> {
    crate::merge_state::owner_groups(tx, issue)
        .iter()
        .filter_map(|group| {
            let valid: Vec<&String> = group.iter().filter(|o| valid_owner(tx, repo, o)).collect();
            let met = valid.iter().any(|o| {
                owner_users(tx, repo, o)
                    .iter()
                    .any(|u| approvers.contains(u))
            });
            (!valid.is_empty() && !met).then(|| {
                valid
                    .into_iter()
                    .map(|o| o.trim_start_matches('@').to_owned())
                    .collect()
            })
        })
        .collect()
}

fn either(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [a, b] => format!("{a} and/or {b}"),
        [rest @ .., last] => format!("{}, and/or {last}", rest.join(", ")),
    }
}

fn owner_blocks(tx: &Tx, issue: &Issue, p: &Pull, rules: &[&Rule]) -> Vec<String> {
    let Some(repo) = base_repo(tx, p) else {
        return Vec::new();
    };
    if !Asks::of(rules).code_owners {
        return Vec::new();
    }
    let tally = tally(tx, issue, repo);
    if tally.changes > 0 {
        return Vec::new();
    }
    unmet_owners(tx, issue, repo, &tally.approvers)
        .iter()
        .map(|names| format!("Waiting on code owner review from {}.", either(names)))
        .collect()
}

fn tally(tx: &Tx, issue: &Issue, repo: &Repo) -> Tally {
    let mut reviewers = BTreeMap::new();
    for review in tx.table::<Reviews>().children(issue.id) {
        if matches!(review.state, ReviewState::Pending | ReviewState::Commented)
            || review.user_id == issue.user_id
            || hubdouble_auth::repo_role(tx, review.user_id, repo) < Some(RepoRole::Write)
        {
            continue;
        }
        let order = order_of(tx, review.id);
        let key = ((order, review.submitted_at, review.id), review.state);
        let last = reviewers.entry(review.user_id).or_insert(key);
        if key.0 > last.0 {
            *last = key;
        }
    }
    let (pusher, push_order) = last_push(tx, issue);
    let approved = || {
        reviewers
            .iter()
            .filter(|(_, entry)| entry.1 == ReviewState::Approved)
    };
    Tally {
        approvals: approved().count(),
        changes: reviewers
            .values()
            .filter(|entry| entry.1 == ReviewState::ChangesRequested)
            .count(),
        approved_since_push: approved()
            .any(|(&user, entry)| user != pusher && (push_order == 0 || entry.0.0 > push_order)),
        approvers: approved().map(|(&user, _)| user).collect(),
    }
}

/// GraphQL `reviewDecision`: `None` when no rule on the base branch asks for reviews.
#[must_use]
pub fn review_decision(tx: &Tx, issue: &Issue, p: &Pull) -> Option<&'static str> {
    let repo = base_repo(tx, p)?;
    let asks = Asks::of(&branch_rules::rules(tx, None, repo, &p.base.ref_name, true));
    asks.any().then(|| decided(tx, issue, repo, &asks))
}

/// Whether the latest review of a reviewer with write access, other than the author, approves
/// or asks for changes. Search's `review:none` finds the pull requests without one, whatever
/// the rules of the base branch ask.
#[must_use]
pub fn has_counted_review(tx: &Tx, issue: &Issue, p: &Pull) -> bool {
    base_repo(tx, p).is_some_and(|repo| {
        let tally = tally(tx, issue, repo);
        tally.approvals > 0 || tally.changes > 0
    })
}

/// The review state that search's `review:required`, `review:approved` and
/// `review:changes_requested` read: the [`review_decision`] when a
/// rule on the base branch asks for reviews, and otherwise `CHANGES_REQUESTED` or `APPROVED`
/// from the latest review of each reviewer with write access, or `None` without either.
#[must_use]
pub fn review_state(tx: &Tx, issue: &Issue, p: &Pull) -> Option<&'static str> {
    let repo = base_repo(tx, p)?;
    let asks = Asks::of(&branch_rules::rules(tx, None, repo, &p.base.ref_name, true));
    if asks.any() {
        return Some(decided(tx, issue, repo, &asks));
    }
    let tally = tally(tx, issue, repo);
    if tally.changes > 0 {
        Some("CHANGES_REQUESTED")
    } else {
        (tally.approvals > 0).then_some("APPROVED")
    }
}

fn decided(tx: &Tx, issue: &Issue, repo: &Repo, asks: &Asks) -> &'static str {
    let tally = tally(tx, issue, repo);
    if tally.changes > 0 {
        "CHANGES_REQUESTED"
    } else if tally.approvals >= asks.approvals.max(1)
        && (!asks.last_push || tally.approved_since_push)
        && (!asks.code_owners || unmet_owners(tx, issue, repo, &tally.approvers).is_empty())
    {
        "APPROVED"
    } else {
        "REVIEW_REQUIRED"
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("{n} {one}")
    } else {
        format!("{n} {many}")
    }
}

pub(crate) fn blocks(tx: &Tx, issue: &Issue, p: &Pull, rules: &[&Rule]) -> Vec<String> {
    let mut out = owner_blocks(tx, issue, p, rules);
    out.extend(review_blocks(tx, issue, p, rules));
    out
}

fn review_blocks(tx: &Tx, issue: &Issue, p: &Pull, rules: &[&Rule]) -> Vec<String> {
    let Some(repo) = base_repo(tx, p) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let asks = Asks::of(rules);
    if asks.any() {
        let tally = tally(tx, issue, repo);
        if tally.changes > 0 {
            out.push(format!(
                "{} by reviewers with write access.",
                plural(
                    tally.changes,
                    "review requesting changes",
                    "reviews requesting changes"
                )
            ));
        } else if tally.approvals < asks.approvals {
            let wanted = if asks.approvals == 1 {
                "1 approving review is".to_owned()
            } else {
                format!("{} approving reviews are", asks.approvals)
            };
            out.push(format!(
                "At least {wanted} required by reviewers with write access."
            ));
        } else if asks.last_push && !tally.approved_since_push {
            out.push("Waiting on 1 reapproval from someone other than the last pusher.".to_owned());
        }
    }
    if asks.threads
        && tx
            .table::<ReviewThreads>()
            .children(issue.id)
            .any(|t| !t.is_resolved)
    {
        out.push(
            "A conversation must be resolved before this pull request can be merged.".to_owned(),
        );
    }
    out
}

/// The test merge of `p` while it still tests the head on `base`: its second parent is the
/// head and its first parent is `base` or a commit `base` reaches, so a check on the test
/// merge of an older head or of a base that was force-pushed away never counts, and a base
/// that is behind is left to the strict status check rule.
pub(crate) fn current_test_merge(
    tx: &Tx,
    git: &Git,
    (p, base, head): (&Pull, ObjectId, ObjectId),
    merge: Option<TestMerge>,
    memo: &mut crate::merge_state::PushMemo,
) -> Result<Option<ObjectId>, ApiError> {
    let (Some((id, Some([first, second]))), Some(repo)) = (merge, p.base.repo_id) else {
        return Ok(None);
    };
    let counts =
        second == head && (first == base || memo.is_ancestor(tx, git, repo, (first, base))?);
    Ok(counts.then_some(id))
}

/// The test merge commit of a pull request, with its parents when it has two.
pub(crate) type TestMerge = (ObjectId, Option<[ObjectId; 2]>);

/// The [`TestMerge`] of `p`, taken from `known` while `merge_commit_sha` still names it, so
/// that a base push does not read the commit of every pull request again.
pub(crate) fn test_merge_of(
    tx: &Tx,
    git: &Git,
    p: &Pull,
    known: Option<TestMerge>,
) -> Result<Option<TestMerge>, ApiError> {
    let (Some(sha), Some(repo)) = (p.merge_commit_sha.as_deref(), p.base.repo_id) else {
        return Ok(None);
    };
    let id: ObjectId = sha.parse()?;
    if let Some(known) = known.filter(|(at, _)| *at == id) {
        return Ok(Some(known));
    }
    let Ok(node) = crate::state::commit_node(git, tx, repo, id) else {
        return Ok(None);
    };
    let parents = match node.commit.parents[..] {
        [first, second] => Some([first, second]),
        _ => None,
    };
    Ok(Some((id, parents)))
}

fn tested_now(
    tx: &Tx,
    git: &Git,
    (p, base): (&Pull, ObjectId),
    method: MergeMethod,
) -> Result<Via, ApiError> {
    let head = p.head.sha.parse()?;
    let merge = test_merge_of(tx, git, p, None)?;
    Ok(Via::Pull {
        head,
        test_merge: current_test_merge(
            tx,
            git,
            (p, base, head),
            merge,
            &mut crate::merge_state::PushMemo::default(),
        )?,
        method,
    })
}

/// The code owner reviews that a merge still waits on, from the owners of the base branch
/// before the merge moves it.
pub(crate) fn owner_violations(
    tx: &Tx,
    actor: &Actor,
    issue: &Issue,
) -> Result<Vec<String>, ApiError> {
    let p = crate::state::pull(issue)?;
    let Some(repo) = base_repo(tx, p) else {
        return Ok(Vec::new());
    };
    let rules = branch_rules::rules(tx, Some(actor), repo, &p.base.ref_name, true);
    Ok(owner_blocks(tx, issue, p, &rules))
}

/// Every rule a merge from `old` to `new` breaks, after the `owners` of
/// [`owner_violations`].
pub(crate) fn merge_violations(
    tx: &Tx,
    git: &Git,
    actor: &Actor,
    issue: &Issue,
    (old, new): (ObjectId, ObjectId),
    (method, owners): (MergeMethod, Vec<String>),
) -> Result<Vec<String>, ApiError> {
    let p = crate::state::pull(issue)?;
    let Some(repo) = base_repo(tx, p) else {
        return Ok(Vec::new());
    };
    let branch = &p.base.ref_name;
    let moves = (Some(old), Some(new));
    let rules = branch_rules::rules(tx, Some(actor), repo, branch, true);
    let mut out = owners;
    out.extend(branch_rules::violations(
        tx,
        git,
        actor,
        (repo, Before::Now),
        branch,
        moves,
        tested_now(tx, git, (p, old), method)?,
    )?);
    out.extend(review_blocks(tx, issue, p, &rules));
    let name = format!("refs/heads/{branch}");
    for v in branch_rules::push_violations(tx, git, actor, (repo, Before::Now), &name, moves)? {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    Ok(out)
}
