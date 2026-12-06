use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;

use http::StatusCode;
use hubdouble_admin::ruleset_repository;
use hubdouble_auth::{Actor, Target, authorize, ruleset_bypass};
use hubdouble_git::{Git, ObjectId, Ref, RefChange};
use hubdouble_model::{
    ApiError, Grant, IssueState, MembershipState, OrgRole, Repo, Requirement, RulesetSource, Scope,
};
use hubdouble_rest::{Ctx, Page, Reply};
use hubdouble_store::{Deleted, Issues, Memberships, Repos, Rulesets, Table, Tx, TxMut};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::branch_rules::{Before, BranchProtection, Guard, Via, protected, refusal};
use crate::common::{Links, ObjectLink, commit_or_prefix, sender};
use crate::data::{Schema, checked, object_body, present};
use crate::refs::nested_ref;
use crate::repos::branch_reply;

const HEADS: &str = "refs/heads/";
const RENAME_DOCS: &str = "https://docs.github.com/rest/branches/branches#rename-a-branch";
const ADMINISTRATION: Requirement = Requirement {
    any_of: &[Grant::write("administration")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};
const WHERE_HEAD_DOCS: &str =
    "https://docs.github.com/rest/commits/commits#list-branches-for-head-commit";
const RAILS_FALSE: [&str; 7] = ["0", "f", "F", "false", "FALSE", "off", "OFF"];

#[derive(Serialize)]
struct ShortBranch {
    name: String,
    commit: ObjectLink,
    protected: bool,
}

fn short_branch(protection: &BranchProtection<'_>, links: &Links, r: &Ref) -> ShortBranch {
    let name = r.name.strip_prefix(HEADS).unwrap_or(&r.name).to_owned();
    ShortBranch {
        commit: ObjectLink {
            sha: r.target,
            url: format!("{}/commits/{}", links.api, r.target),
        },
        protected: protection.covers(&name),
        name,
    }
}

fn runs(name: &str) -> impl Iterator<Item = &str> {
    let mut rest = name;
    std::iter::from_fn(move || {
        let first = rest.chars().next()?;
        let digits = first.is_ascii_digit();
        let end = rest
            .find(|c: char| c.is_ascii_digit() != digits)
            .unwrap_or(rest.len());
        let (run, tail) = rest.split_at(end);
        rest = tail;
        Some(run)
    })
}

/// The order of GitHub's branch lists: each run of digits compares as a number, the rest by
/// bytes, and two names that compare equal that way compare by bytes.
#[must_use]
pub fn natural(a: &str, b: &str) -> Ordering {
    let number = |run: &str| run.trim_start_matches('0').len();
    let (mut left, mut right) = (runs(a), runs(b));
    loop {
        let order = match (left.next(), right.next()) {
            (Some(x), Some(y))
                if x.starts_with(|c: char| c.is_ascii_digit())
                    && y.starts_with(|c: char| c.is_ascii_digit()) =>
            {
                number(x)
                    .cmp(&number(y))
                    .then_with(|| x.trim_start_matches('0').cmp(y.trim_start_matches('0')))
            }
            (Some(x), Some(y)) => x.cmp(y),
            (None, Some(_)) => Ordering::Less,
            (Some(_), None) => Ordering::Greater,
            (None, None) => return a.cmp(b),
        };
        if order != Ordering::Equal {
            return order;
        }
    }
}

fn in_order(a: &Ref, b: &Ref) -> Ordering {
    natural(&a.name, &b.name)
}

fn order_window(heads: &mut [Ref], start: usize, end: usize) {
    let (start, end) = (start.min(heads.len()), end.min(heads.len()));
    if start >= end {
        return;
    }
    if end < heads.len() {
        heads.select_nth_unstable_by(end, in_order);
    }
    if start > 0 {
        heads[..end].select_nth_unstable_by(start, in_order);
    }
    heads[start..end].sort_by(in_order);
}

pub(crate) fn list_branches(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let links = Links::of(ctx)?;
    let tx = ctx.tx();
    let wanted = ctx
        .query()
        .get("protected")
        .filter(|v| !v.is_empty())
        .map(|v| !RAILS_FALSE.contains(&v));
    let protection = BranchProtection::of(tx, repo);
    let mut heads = ctx.git().refs(tx, repo.id, HEADS);
    if let Some(wanted) = wanted {
        heads
            .retain(|r| protection.covers(r.name.strip_prefix(HEADS).unwrap_or(&r.name)) == wanted);
    }
    let Page { page, per_page } = ctx.page_params()?;
    let start = (page - 1).saturating_mul(per_page);
    order_window(&mut heads, start, start.saturating_add(per_page));
    ctx.page(&heads, |r| short_branch(&protection, &links, r))
}

pub(crate) fn branches_where_head(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let given = ctx.param("commit_sha")?;
    let (git, tx) = (ctx.git(), ctx.tx());
    if !git.has_refs(tx, repo.id) {
        return Err(ApiError::conflict("Git Repository is empty.").with_docs(WHERE_HEAD_DOCS));
    }
    let commit: ObjectId = commit_or_prefix(git, tx, repo.id, given)
        .map(|(id, _)| id)
        .ok_or_else(|| {
            ApiError::unprocessable(format!("No commit found for SHA: {given}"))
                .with_docs(WHERE_HEAD_DOCS)
        })?;
    let links = Links::of(ctx)?;
    let protection = BranchProtection::of(tx, repo);
    let mut at_commit: Vec<Ref> = git
        .refs(tx, repo.id, HEADS)
        .into_iter()
        .filter(|r| r.target == commit)
        .collect();
    at_commit.sort_by(in_order);
    let heads: Vec<ShortBranch> = at_commit
        .iter()
        .map(|r| short_branch(&protection, &links, r))
        .collect();
    Reply::json(&heads)
}

#[derive(Deserialize)]
struct NewName {
    #[serde(default, deserialize_with = "present")]
    new_name: Option<Value>,
}

pub(crate) fn rename_branch(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let old = ctx.param("branch")?.to_owned();
    let body: NewName = object_body(ctx)?;
    let mut schema = Schema::default();
    let new = schema.string(body.new_name, "new_name");
    schema.check()?;
    let new = checked(new)?;
    let repo: Arc<Repo> = Arc::clone(ctx.repo()?);
    let (git, tx) = (ctx.git(), ctx.tx());
    let (old_ref, new_ref) = (format!("{HEADS}{old}"), format!("{HEADS}{new}"));
    let tip = git
        .resolve_ref(tx, repo.id, &old_ref)
        .map_err(|_| ApiError::new(404, "Branch not found").with_docs(RENAME_DOCS))?;
    let default = old == repo.default_branch;
    if default || protected(tx, &repo, &old) {
        authorize(tx, ctx.actor(), &ADMINISTRATION, Target::Repo(&repo))
            .map_err(|e| e.with_docs(RENAME_DOCS))?;
    }
    if git.resolve_ref(tx, repo.id, &new_ref).is_ok()
        || nested_ref(tx, git, repo.id, &new_ref, &old_ref)
    {
        return Err(ApiError::unprocessable("Reference already exists").with_docs(RENAME_DOCS));
    }
    let open_base = tx.table::<Issues>().in_repo(repo.id).any(|issue| {
        issue.state == IssueState::Open
            && issue.pull.as_ref().is_some_and(|p| p.base.ref_name == old)
    });
    if open_base {
        return Err(ApiError::unprocessable(
            "hubdouble cannot rename a branch that open pull requests are based on",
        )
        .with_docs(RENAME_DOCS));
    }
    let new_default = default.then(|| Repo {
        default_branch: new.clone(),
        ..Repo::clone(&repo)
    });
    let after = new_default.as_ref().unwrap_or(&repo);
    if !rulesets_allow_rename(tx, ctx.actor(), (&repo, after), (&old, &new)) {
        return Err(
            ApiError::forbidden("The rulesets of this branch do not allow renaming it")
                .with_docs(RENAME_DOCS),
        );
    }
    let guard = Guard {
        tx,
        git,
        actor: ctx.actor(),
        repo: after,
        before: Before::Now,
    };
    let violations = guard
        .check(&new_ref, (None, Some(tip)), Via::Push)
        .map_err(|e| e.with_docs(RENAME_DOCS))?;
    if !violations.is_empty() {
        return Err(refusal(422, &violations, RENAME_DOCS));
    }
    let account = sender(ctx.actor())?.id;
    let (tx, git) = ctx.tx_mut_and_git()?;
    if let Some(new_default) = new_default {
        tx.table_mut::<Repos>().replace(new_default)?;
    }
    let refused = |e| ApiError::from(e).with_docs(RENAME_DOCS);
    git.update_ref(tx, repo.id, account, &new_ref, None, Some(tip), false)
        .map_err(refused)?;
    git.update_ref(tx, repo.id, account, &old_ref, Some(tip), None, true)
        .map_err(refused)?;
    let mut renames = tx.table_mut::<BranchRenames>();
    let renames = &mut renames.get_mut().0;
    renames.remove(&(repo.id, new.clone()));
    for ((id, _), current) in renames.iter_mut() {
        if *id == repo.id && *current == old {
            current.clone_from(&new);
        }
    }
    renames.insert((repo.id, old), new.clone());
    Ok(branch_reply(ctx, new)?.status(StatusCode::CREATED))
}

/// The branch names that a rename gave up, by repository ID and old name, with the name the
/// branch took, so a read of an old name can redirect as GitHub's does.
#[derive(Clone, Default)]
pub struct BranchRenames(BTreeMap<(i64, String), String>);

impl Table for BranchRenames {}

impl BranchRenames {
    /// How many renamed names the table holds for the repository `repo_id`.
    #[must_use]
    pub fn in_repo(&self, repo_id: i64) -> usize {
        self.0.keys().filter(|(repo, _)| *repo == repo_id).count()
    }

    /// The name a branch now has after the renames that started at `name`, if `name` was
    /// renamed; at most one name per rename, so a cycle ends.
    pub(crate) fn current(&self, repo_id: i64, name: &str) -> Option<String> {
        let mut found = self.0.get(&(repo_id, name.to_owned()))?;
        for _ in 0..self.0.len() {
            match self.0.get(&(repo_id, found.clone())) {
                Some(next) => found = next,
                None => break,
            }
        }
        Some(found.clone())
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a ref subscriber returns a Result"
)]
pub(crate) fn forget_reused_name(
    tx: &mut TxMut<'_>,
    _: &Git,
    change: &RefChange,
) -> Result<(), ApiError> {
    if change.old.is_none()
        && change.new.is_some()
        && let Some(branch) = change.name.strip_prefix(HEADS)
    {
        let key = (change.repo_id, branch.to_owned());
        if tx.table::<BranchRenames>().0.contains_key(&key) {
            tx.table_mut::<BranchRenames>().get_mut().0.remove(&key);
        }
    }
    Ok(())
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
pub(crate) fn forget_renames(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    if let Deleted::Repo(repo) = deleted
        && tx.table::<BranchRenames>().in_repo(repo.id) > 0
    {
        tx.table_mut::<BranchRenames>()
            .get_mut()
            .0
            .retain(|(id, _), _| *id != repo.id);
    }
    Ok(())
}

fn org_admin(tx: &Tx, actor: &Actor, org: i64) -> bool {
    matches!(actor, Actor::User { user, .. } if tx
        .table::<Memberships>()
        .of(org, user.id)
        .is_some_and(|m| m.role == OrgRole::Admin && m.state == MembershipState::Active))
}

fn rulesets_allow_rename(
    tx: &Tx,
    actor: &Actor,
    (repo, renamed): (&Repo, &Repo),
    (old, new): (&str, &str),
) -> bool {
    let default = old == repo.default_branch;
    let (before, after) = (
        ruleset_repository(tx, repo),
        ruleset_repository(tx, renamed),
    );
    tx.table::<Rulesets>()
        .iter()
        .filter(|r| r.applies_to_branch(before, old))
        .filter(|r| !ruleset_bypass(tx, actor, repo, r).skips(false))
        .all(|r| {
            let blocks_force_push = r
                .rules
                .iter()
                .any(|rule| rule.rule_type == "non_fast_forward");
            let leaves_org_rules = r.source_type == RulesetSource::Organization
                && !r.applies_to_branch(after, new)
                && !org_admin(tx, actor, repo.owner_id);
            let default_held = default && blocks_force_push;
            !default_held && !leaves_org_rules
        })
}

#[cfg(test)]
mod tests {
    use hubdouble_git::{ObjectId, Ref};

    use super::{in_order, natural, order_window};

    #[test]
    fn a_page_window_holds_the_branches_a_full_sort_puts_there() {
        // Given 257 branch names in no order
        let heads: Vec<Ref> = (0..257)
            .map(|n| Ref {
                name: format!("refs/heads/{}-fix/{}", (n * 37) % 101, n % 7),
                target: ObjectId([0; 20]),
            })
            .collect();
        let mut sorted = heads.clone();
        sorted.sort_by(in_order);

        // When each page of several sizes is put in order on its own
        // Then each window holds the names that a full sort puts at those places, in that order
        for per_page in [1, 30, 100] {
            for start in (0..300).step_by(per_page) {
                let mut window = heads.clone();
                order_window(&mut window, start, start + per_page);
                let end = (start + per_page).min(heads.len());
                let start = start.min(end);
                assert_eq!(window[start..end], sorted[start..end], "{start}..{end}");
            }
        }
    }

    #[test]
    fn branch_names_sort_with_numbers_as_numbers() {
        // Given branch names in the order live `gh api 'repos/cli/cli/branches?per_page=100' --paginate` answered on 2026-12-03
        let live = [
            "refs/heads/1119-support-for-owner-based-queries",
            "refs/heads/3521-use-current-branch-as-ref-for-gh-workflow-run",
            "refs/heads/8218-login-is-required",
            "refs/heads/8218-login-is-required-1",
            "refs/heads/8761/allow-multiple-items-in-nested-array",
            "refs/heads/9572-self-boostrap-debian-repo-tooling",
            "refs/heads/10077-gh-pr-view-cannot-find-pr",
            "refs/heads/12357-gh-browse-mistakes-short-hash",
            "refs/heads/bump-go-1.25.0",
            "refs/heads/bump-go-1.25.1",
            "refs/heads/bump-go-1.25.6",
            "refs/heads/copilot/genetic-goose",
        ];

        // When they are sorted from the reverse order
        let mut sorted: Vec<&str> = live.iter().rev().copied().collect();
        sorted.sort_by(|a, b| natural(a, b));

        // Then they come back in the live order
        assert_eq!(sorted, live);
    }
}
