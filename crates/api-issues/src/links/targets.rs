use std::collections::{BTreeMap, btree_map::IntoValues};
use std::sync::Arc;

use hubdouble_model::{Issue, Repo};
use hubdouble_store::{Accounts, Issues, Repos, Tx, local_reference, named_reference};

use super::{IssueLinks, closing_references, referenced_issue};

const MAX_CLOSING_ISSUES: usize = 10;

pub(crate) struct ClosingIssue<'a> {
    pub(crate) issue: &'a Arc<Issue>,
    keyword: bool,
    manual: bool,
}

impl ClosingIssue<'_> {
    pub(crate) fn matches(&self, user_linked_only: bool, exclude_user_linked: bool) -> bool {
        (!user_linked_only && self.keyword) || (!exclude_user_linked && self.manual)
    }
}

/// The issues that a pull request closes, by ID, as a query keeps them for each issue it reads.
pub(crate) struct ClosedIssues(Vec<(i64, bool, bool)>);

impl ClosedIssues {
    pub(crate) fn of(tx: &Tx, pull: &Issue) -> Self {
        let closed = tx.table::<Repos>().get(pull.repo_id).map(|repo| {
            pull_closing_issues(tx, pull, repo)
                .map(|link| (link.issue.id, link.keyword, link.manual))
                .collect()
        });
        Self(closed.unwrap_or_default())
    }

    pub(crate) fn closes(
        &self,
        issue: i64,
        user_linked_only: bool,
        exclude_user_linked: bool,
    ) -> bool {
        self.0.iter().any(|&(id, keyword, manual)| {
            id == issue && (!user_linked_only && keyword || !exclude_user_linked && manual)
        })
    }
}

type ClosingIssues<'a> = IntoValues<i64, ClosingIssue<'a>>;

pub(crate) fn pull_closing_issues<'a>(tx: &'a Tx, pull: &Issue, repo: &Repo) -> ClosingIssues<'a> {
    let issues = tx.table::<Issues>();
    let manual = tx
        .table::<IssueLinks>()
        .referring(pull.id)
        .filter_map(|link| issues.get(link.issue_id));
    select(tx, pull, repo, manual)
}

/// The issues that the pull request closes, by a closing keyword or a manual link.
pub fn closing_issues<'a>(tx: &'a Tx, pull: &Issue) -> impl Iterator<Item = &'a Arc<Issue>> {
    tx.table::<Repos>()
        .get(pull.repo_id)
        .map(|repo| pull_closing_issues(tx, pull, repo))
        .into_iter()
        .flatten()
        .map(|link| link.issue)
}

/// The pull requests that may close the issue: those whose body may name it after a closing
/// keyword, and those linked to it by hand. A superset of the pull requests whose
/// [`closing_issues`] hold the issue, in which a pull request may occur more than once.
pub fn closing_pull_candidates<'a>(
    tx: &'a Tx,
    issue: &Issue,
) -> impl Iterator<Item = &'a Arc<Issue>> {
    let issues = tx.table::<Issues>();
    let manual = tx
        .table::<IssueLinks>()
        .children(issue.id)
        .filter_map(|link| issues.get(link.pull_issue_id));
    keyword_candidates(tx, issue).chain(manual)
}

pub(crate) fn keyword_candidates<'a>(
    tx: &'a Tx,
    issue: &Issue,
) -> impl Iterator<Item = &'a Arc<Issue>> {
    let issues = tx.table::<Issues>();
    let named = tx.table::<Repos>().get(issue.repo_id).and_then(|repo| {
        let owner = tx.table::<Accounts>().get(repo.owner_id)?;
        Some(named_reference(&owner.login, &repo.name, issue.number))
    });
    issues
        .referring(local_reference(issue.repo_id, issue.number))
        .chain(named.into_iter().flat_map(|key| issues.referring(key)))
}

fn select<'a>(
    tx: &'a Tx,
    pull: &Issue,
    repo: &Repo,
    manual: impl Iterator<Item = &'a Arc<Issue>>,
) -> ClosingIssues<'a> {
    let mut targets = BTreeMap::new();
    if let Some(body) = pull.body.as_deref().filter(|_| {
        pull.pull
            .as_ref()
            .is_some_and(|p| p.base.ref_name == repo.default_branch)
    }) {
        for issue in closing_references(body, &tx.config().web_url)
            .filter_map(|(qualifier, number)| referenced_issue(tx, pull.repo_id, qualifier, number))
        {
            targets.insert(
                issue.id,
                ClosingIssue {
                    issue,
                    keyword: true,
                    manual: false,
                },
            );
        }
    }
    for issue in manual {
        targets
            .entry(issue.id)
            .or_insert(ClosingIssue {
                issue,
                keyword: false,
                manual: false,
            })
            .manual = true;
    }
    if targets.len() > MAX_CLOSING_ISSUES {
        let mut manual_slots = targets
            .values()
            .filter(|target| target.manual)
            .count()
            .min(MAX_CLOSING_ISSUES);
        let mut keyword_slots = MAX_CLOSING_ISSUES - manual_slots;
        targets.retain(|_, target| {
            let remaining = if target.manual {
                &mut manual_slots
            } else {
                &mut keyword_slots
            };
            let keep = *remaining > 0;
            *remaining = remaining.saturating_sub(1);
            keep
        });
    }
    targets.into_values()
}
