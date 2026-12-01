use std::collections::{BTreeMap, btree_map::IntoValues};
use std::sync::Arc;

use hubdouble_model::{Issue, Repo};
use hubdouble_store::{Issues, Repos, Tx};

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

/// The pull requests that close the issue, by a closing keyword or a manual link. A pull
/// request may occur twice.
pub fn closing_pulls<'a>(tx: &'a Tx, issue: &'a Issue) -> impl Iterator<Item = &'a Arc<Issue>> {
    let issues = tx.table::<Issues>();
    let manual = tx
        .table::<IssueLinks>()
        .children(issue.id)
        .filter_map(|link| issues.get(link.pull_issue_id));
    issues
        .referring(issue.number)
        .chain(manual)
        .filter(move |pull| closing_issues(tx, pull).any(|closed| closed.id == issue.id))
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
