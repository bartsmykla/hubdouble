use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use foldhash::fast::FixedState;
use hubdouble_model::{Account, ApiError, Environment, Installation, Repo, RulesetSource, Team};

use crate::blobs::Blobs;
use crate::rows::{Entity, Rows};
use crate::store::TxMut;
use crate::tables::{
    Accounts, ActivityEvents, Apps, CheckRuns, CheckSuites, Deliveries, Environments,
    Installations, IssueComments, Issues, Labels, Memberships, Reactions, ReleaseAssets, Releases,
    RepoRedirects, Repos, ReviewComments, ReviewThreads, Reviews, Rulesets, Statuses, Teams,
    Tokens, WorkflowJobs, WorkflowRuns,
};

/// An entity that [`TxMut::delete`] removes.
#[derive(Debug, Clone, PartialEq)]
pub enum Deleted {
    Repo(Arc<Repo>),
    Team(Arc<Team>),
    /// A user or an organization.
    Account(Arc<Account>),
    Environment(Arc<Environment>),
    /// An App installation: every token made for it goes with it. An account's installations,
    /// and those of the Apps it owns, go before the account and before the bots of those Apps.
    Installation(Arc<Installation>),
}

/// Removes a crate's own rows of a deleted entity inside the deleting transaction. It runs
/// before the store drops its own rows, so the repository's issues, runs and memberships are
/// still there to find the side rows they key.
pub type DeletionSubscriber = fn(&mut TxMut<'_>, &Deleted) -> Result<(), ApiError>;

#[derive(Default)]
struct Gone {
    teams: HashSet<i64>,
    repos: HashSet<i64>,
    accounts: BTreeSet<i64>,
    installed_on: Option<HashMap<i64, Vec<i64>>>,
}

impl Gone {
    fn installed_on(&mut self, tx: &TxMut<'_>, account_id: i64) -> &[i64] {
        let by_account = self.installed_on.get_or_insert_with(|| {
            let mut by_account: HashMap<i64, Vec<i64>> = HashMap::new();
            for installation in tx.table::<Installations>().iter() {
                by_account
                    .entry(installation.account_id)
                    .or_default()
                    .push(installation.id);
            }
            by_account
        });
        by_account.get(&account_id).map_or(&[], Vec::as_slice)
    }
}

pub(crate) fn delete(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    let mut gone = Gone::default();
    delete_with(tx, deleted, &mut gone)?;
    drop_repo_grants(tx, &gone.repos);
    drop_issue_references(tx, &gone);
    drop_accounts(tx, &gone.accounts);
    Ok(())
}

fn drop_issue_references(tx: &mut TxMut<'_>, gone: &Gone) {
    if gone.teams.is_empty() && gone.accounts.is_empty() {
        return;
    }
    let account = |id: &i64| gone.accounts.contains(id);
    let named: Vec<_> = tx
        .table::<Issues>()
        .iter()
        .filter(|i| {
            i.assignee_ids.iter().any(account)
                || i.pull.as_ref().is_some_and(|p| {
                    p.requested_reviewers.iter().any(account)
                        || p.requested_teams.iter().any(|t| gone.teams.contains(t))
                })
        })
        .cloned()
        .collect();
    replace_each(tx, named, |issue| {
        issue.assignee_ids.retain(|a| !account(a));
        if let Some(pull) = issue.pull.as_mut() {
            pull.requested_reviewers.retain(|r| !account(r));
            pull.requested_teams.retain(|t| !gone.teams.contains(t));
        }
    });
}

enum Work {
    Start(Deleted),
    Repo(i64),
    Team(i64),
    Resume(Deleted, Step),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Start,
    Teams,
    Bots,
    Nested,
    Environments,
    Finish,
}

impl Step {
    fn next(self) -> Self {
        match self {
            Self::Start => Self::Teams,
            Self::Teams => Self::Bots,
            Self::Bots => Self::Nested,
            Self::Nested => Self::Environments,
            Self::Environments | Self::Finish => Self::Finish,
        }
    }
}

fn delete_with(tx: &mut TxMut<'_>, deleted: &Deleted, gone: &mut Gone) -> Result<(), ApiError> {
    let mut work = vec![Work::Start(deleted.clone())];
    while let Some(next) = work.pop() {
        let (deleted, step) = match next {
            Work::Resume(deleted, step) => (deleted, step),
            Work::Start(deleted) => (deleted, Step::Start),
            Work::Repo(id) => match tx.table::<Repos>().get(id) {
                Some(repo) => (Deleted::Repo(repo.clone()), Step::Start),
                None => continue,
            },
            Work::Team(id) => match tx.table::<Teams>().get(id) {
                Some(team) => (Deleted::Team(team.clone()), Step::Start),
                None => continue,
            },
        };
        if step == Step::Start && !gone.start(&deleted) {
            continue;
        }
        if step == Step::Finish {
            finish(tx, &deleted)?;
            continue;
        }
        let children = children(tx, &deleted, step, gone);
        work.push(Work::Resume(deleted, step.next()));
        work.extend(children.into_iter().rev());
    }
    Ok(())
}

impl Gone {
    fn start(&mut self, deleted: &Deleted) -> bool {
        match deleted {
            Deleted::Repo(repo) => self.repos.insert(repo.id),
            Deleted::Team(team) => self.teams.insert(team.id),
            Deleted::Account(account) => self.accounts.insert(account.id),
            Deleted::Environment(_) | Deleted::Installation(_) => true,
        }
    }
}

fn children(tx: &TxMut<'_>, deleted: &Deleted, step: Step, gone: &mut Gone) -> Vec<Work> {
    match (step, deleted) {
        (Step::Start, Deleted::Account(account)) => tx
            .table::<Repos>()
            .children(account.id)
            .map(|r| Work::Repo(r.id))
            .collect(),
        (Step::Teams, Deleted::Account(account)) => {
            let table = tx.table::<Teams>();
            let (roots, nested): (Vec<_>, Vec<_>) = table
                .children(account.id)
                .partition(|t| t.parent_id.is_none_or(|p| table.get(p).is_none()));
            roots
                .into_iter()
                .chain(nested)
                .map(|t| Work::Team(t.id))
                .collect()
        }
        (Step::Bots, Deleted::Account(account)) => {
            let apps = tx.table::<Apps>();
            let rows = tx.table::<Installations>();
            let on_account = gone
                .installed_on(tx, account.id)
                .iter()
                .filter_map(|id| rows.get(*id));
            let of_apps = apps
                .children(account.id)
                .flat_map(|app| rows.children(app.id))
                .filter(|i| i.account_id != account.id);
            let installations = on_account
                .chain(of_apps)
                .map(|i| Work::Start(Deleted::Installation(i.clone())));
            let bots = apps
                .children(account.id)
                .filter_map(|a| tx.table::<Accounts>().get(a.bot_id).cloned())
                .map(|bot| Work::Start(Deleted::Account(bot)));
            installations.chain(bots).collect()
        }
        (Step::Nested, Deleted::Team(team)) => descendants(tx, team.id, |tx, id| {
            tx.table::<Teams>().child_teams(id).map(|t| t.id).collect()
        })
        .into_iter()
        .map(Work::Team)
        .collect(),
        (Step::Nested, Deleted::Repo(repo)) if repo.is_private() => {
            descendants(tx, repo.id, |tx, id| {
                tx.table::<Repos>()
                    .forks(id)
                    .filter(|r| r.is_private())
                    .map(|r| r.id)
                    .collect()
            })
            .into_iter()
            .map(Work::Repo)
            .collect()
        }
        (Step::Environments, Deleted::Repo(repo)) => tx
            .table::<Environments>()
            .in_repo(repo.id)
            .map(|e| Work::Start(Deleted::Environment(e.clone())))
            .collect(),
        _ => Vec::new(),
    }
}

fn finish(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    for subscriber in tx.deletion_subscribers().iter() {
        subscriber(tx, deleted)?;
    }
    match deleted {
        Deleted::Repo(repo) => {
            adopt_forks(tx, repo);
            drop_repo(tx, repo.id);
        }
        Deleted::Team(team) => {
            tx.table_mut::<Teams>().remove(team.id);
        }
        Deleted::Account(_) => {}
        Deleted::Environment(environment) => {
            tx.table_mut::<Environments>().remove(environment.id);
        }
        Deleted::Installation(installation) => {
            let id = installation.id;
            let tokens: Vec<i64> = tx
                .table::<Tokens>()
                .children(id)
                .filter(|t| t.installation_id == Some(id))
                .map(|t| t.id)
                .collect();
            tx.table_mut::<Tokens>().remove_all(tokens);
            tx.table_mut::<Installations>().remove(id);
        }
    }
    Ok(())
}

fn descendants(
    tx: &TxMut<'_>,
    root: i64,
    children: impl Fn(&TxMut<'_>, i64) -> Vec<i64>,
) -> Vec<i64> {
    let mut seen: HashSet<i64, FixedState> = HashSet::default();
    let mut stack = children(tx, root);
    let mut order = Vec::new();
    while let Some(id) = stack.pop() {
        if id != root && seen.insert(id) {
            order.push(id);
            stack.extend(children(tx, id));
        }
    }
    order.reverse();
    order
}

fn replace_each<E: Entity + Clone>(tx: &mut TxMut<'_>, rows: Vec<Arc<E>>, change: impl Fn(&mut E))
where
    Rows<E>: crate::store::Table,
{
    for row in rows {
        let mut changed = (*row).clone();
        change(&mut changed);
        let _ = tx.table_mut::<Rows<E>>().replace(changed);
    }
}

fn adopt_forks(tx: &mut TxMut<'_>, repo: &Repo) {
    let repos = tx.table::<Repos>();
    let (parent, heir) = match repo.fork_of {
        Some(parent) => (Some(parent), None),
        None => match repos.heir(repo.id) {
            Some(heir) => (Some(heir.id), Some(heir.id)),
            None => return,
        },
    };
    let forks: Vec<_> = repos.forks(repo.id).cloned().collect();
    replace_each(tx, forks, |fork| {
        fork.fork_of = if Some(fork.id) == heir { None } else { parent };
    });
}

fn drop_repo(tx: &mut TxMut<'_>, repo_id: i64) {
    tx.table_mut::<IssueComments>().remove_in_repo(repo_id);
    tx.table_mut::<Reviews>().remove_in_repo(repo_id);
    tx.table_mut::<ReviewComments>().remove_in_repo(repo_id);
    tx.table_mut::<ReviewThreads>().remove_in_repo(repo_id);
    tx.table_mut::<Reactions>().remove_in_repo(repo_id);
    tx.table_mut::<Labels>().remove_in_repo(repo_id);
    tx.table_mut::<CheckRuns>().remove_in_repo(repo_id);
    tx.table_mut::<CheckSuites>().remove_in_repo(repo_id);
    tx.table_mut::<Statuses>().remove_in_repo(repo_id);
    let blobs: Vec<String> = tx
        .table::<ReleaseAssets>()
        .in_repo(repo_id)
        .map(|a| a.blob_id.clone())
        .chain(
            tx.table::<WorkflowJobs>()
                .in_repo(repo_id)
                .filter_map(|j| j.log_blob_id.clone()),
        )
        .collect();
    let mut table = tx.table_mut::<Blobs>();
    for id in &blobs {
        table.remove(id);
    }
    tx.table_mut::<ReleaseAssets>().remove_in_repo(repo_id);
    tx.table_mut::<Releases>().remove_in_repo(repo_id);
    tx.table_mut::<WorkflowJobs>().remove_in_repo(repo_id);
    tx.table_mut::<WorkflowRuns>().remove_in_repo(repo_id);
    tx.table_mut::<Rulesets>().remove_in_repo(repo_id);
    tx.table_mut::<ActivityEvents>().remove_in_repo(repo_id);
    tx.table_mut::<Issues>().remove_in_repo(repo_id);
    let heads: Vec<_> = tx
        .table::<Issues>()
        .pulls_with_head_repo(repo_id)
        .cloned()
        .collect();
    replace_each(tx, heads, |issue| {
        if let Some(pull) = issue.pull.as_mut() {
            pull.head.repo_id = None;
        }
    });
    tx.table_mut::<Repos>().remove(repo_id);
}

fn drop_repo_grants(tx: &mut TxMut<'_>, repos: &HashSet<i64>) {
    if repos.is_empty() {
        return;
    }
    let teams: Vec<_> = tx
        .table::<Teams>()
        .iter()
        .filter(|t| t.repos.iter().any(|r| repos.contains(&r.repo_id)))
        .cloned()
        .collect();
    replace_each(tx, teams, |team| {
        team.repos.retain(|r| !repos.contains(&r.repo_id));
    });
    let installations: Vec<_> = tx
        .table::<Installations>()
        .iter()
        .filter(|i| i.repo_ids.iter().any(|id| repos.contains(id)))
        .cloned()
        .collect();
    replace_each(tx, installations, |i| {
        i.repo_ids.retain(|id| !repos.contains(id));
    });
    let tokens: Vec<_> = tx
        .table::<Tokens>()
        .iter()
        .filter(|t| {
            t.repo_ids
                .as_ref()
                .is_some_and(|ids| ids.iter().any(|id| repos.contains(id)))
        })
        .cloned()
        .collect();
    replace_each(tx, tokens, |t| {
        if let Some(ids) = t.repo_ids.as_mut() {
            ids.retain(|id| !repos.contains(id));
        }
    });
    tx.table_mut::<RepoRedirects>()
        .get_mut()
        .forget_all(|id| repos.contains(&id));
}

fn drop_accounts(tx: &mut TxMut<'_>, accounts: &BTreeSet<i64>) {
    if accounts.is_empty() {
        return;
    }
    let gone = |id: &i64| accounts.contains(id);
    tx.table_mut::<Memberships>()
        .remove_where(|m| gone(&m.org_id) || gone(&m.user_id));
    let mut teams: Vec<_> = accounts
        .iter()
        .flat_map(|&id| {
            tx.table::<Teams>()
                .teams_of(id)
                .cloned()
                .collect::<Vec<_>>()
        })
        .collect();
    teams.sort_unstable_by_key(|t| t.id);
    teams.dedup_by_key(|t| t.id);
    replace_each(tx, teams, |team| {
        team.members.retain(|m| !gone(&m.user_id));
    });
    let mut repos: Vec<_> = accounts
        .iter()
        .flat_map(|&id| tx.table::<Repos>().collaborating(id).cloned())
        .collect();
    repos.sort_unstable_by_key(|r| r.id);
    repos.dedup_by_key(|r| r.id);
    replace_each(tx, repos, |repo| {
        repo.collaborators.retain(|c| !gone(&c.user_id));
    });
    let apps: HashSet<i64> = accounts
        .iter()
        .flat_map(|&id| tx.table::<Apps>().children(id).map(|a| a.id))
        .collect();
    tx.table_mut::<Tokens>().remove_where(|t| {
        t.user_id.is_some_and(|u| gone(&u)) || t.app_id.is_some_and(|a| apps.contains(&a))
    });
    for app in &apps {
        tx.table_mut::<Deliveries>().remove_children(*app);
    }
    tx.table_mut::<Apps>().remove_all(apps);
    tx.table_mut::<Rulesets>()
        .remove_where(|r| r.source_type == RulesetSource::Organization && gone(&r.source_id));
    let mut table = tx.table_mut::<Accounts>();
    for &id in accounts {
        table.remove(id);
    }
}
