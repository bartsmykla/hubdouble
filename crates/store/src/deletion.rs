use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use hubdouble_model::{Account, ApiError, Environment, Repo, RulesetSource, Team};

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

fn delete_with(tx: &mut TxMut<'_>, deleted: &Deleted, gone: &mut Gone) -> Result<(), ApiError> {
    let started = match deleted {
        Deleted::Repo(repo) => gone.repos.insert(repo.id),
        Deleted::Team(team) => gone.teams.insert(team.id),
        Deleted::Account(account) => gone.accounts.insert(account.id),
        Deleted::Environment(_) => true,
    };
    if !started {
        return Ok(());
    }
    if let Deleted::Account(account) = deleted {
        let repos: Vec<i64> = tx
            .table::<Repos>()
            .children(account.id)
            .map(|r| r.id)
            .collect();
        for id in repos {
            if let Some(repo) = tx.table::<Repos>().get(id).cloned() {
                delete_with(tx, &Deleted::Repo(repo), gone)?;
            }
        }
        let table = tx.table::<Teams>();
        let (roots, nested): (Vec<_>, Vec<_>) = table
            .children(account.id)
            .partition(|t| t.parent_id.is_none_or(|p| table.get(p).is_none()));
        let teams: Vec<i64> = roots.into_iter().chain(nested).map(|t| t.id).collect();
        for id in teams {
            if let Some(team) = tx.table::<Teams>().get(id).cloned() {
                delete_with(tx, &Deleted::Team(team), gone)?;
            }
        }
        let bots: Vec<_> = tx
            .table::<Apps>()
            .children(account.id)
            .filter_map(|a| tx.table::<Accounts>().get(a.bot_id).cloned())
            .collect();
        for bot in bots {
            delete_with(tx, &Deleted::Account(bot), gone)?;
        }
    }
    delete_nested(tx, deleted, gone)?;
    if let Deleted::Repo(repo) = deleted {
        let environments: Vec<_> = tx
            .table::<Environments>()
            .in_repo(repo.id)
            .cloned()
            .collect();
        for environment in environments {
            delete_with(tx, &Deleted::Environment(environment), gone)?;
        }
    }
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
    }
    Ok(())
}

fn delete_nested(tx: &mut TxMut<'_>, deleted: &Deleted, gone: &mut Gone) -> Result<(), ApiError> {
    if let Deleted::Team(team) = deleted {
        let rows = tx.table::<Teams>().len();
        let children = descendants(tx, (team.id, rows), |tx, id| {
            tx.table::<Teams>().child_teams(id).map(|t| t.id).collect()
        });
        for id in children {
            if let Some(child) = tx.table::<Teams>().get(id).cloned() {
                delete_with(tx, &Deleted::Team(child), gone)?;
            }
        }
    }
    if let Deleted::Repo(repo) = deleted
        && repo.is_private()
    {
        let rows = tx.table::<Repos>().len();
        let forks = descendants(tx, (repo.id, rows), |tx, id| {
            tx.table::<Repos>()
                .forks(id)
                .filter(|r| r.is_private())
                .map(|r| r.id)
                .collect()
        });
        for id in forks {
            if let Some(fork) = tx.table::<Repos>().get(id).cloned() {
                delete_with(tx, &Deleted::Repo(fork), gone)?;
            }
        }
    }
    Ok(())
}

fn descendants(
    tx: &TxMut<'_>,
    (root, rows): (i64, usize),
    children: impl Fn(&TxMut<'_>, i64) -> Vec<i64>,
) -> Vec<i64> {
    let mut stack = vec![root];
    let mut order = Vec::new();
    while let Some(id) = stack.pop()
        && order.len() <= rows
    {
        order.push(id);
        stack.extend(children(tx, id));
    }
    order.reverse();
    order.pop();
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
    let installations: HashSet<i64> = tx
        .table::<Installations>()
        .iter()
        .filter(|i| gone(&i.account_id) || apps.contains(&i.app_id))
        .map(|i| i.id)
        .collect();
    tx.table_mut::<Tokens>().remove_where(|t| {
        t.user_id.is_some_and(|u| gone(&u))
            || t.app_id.is_some_and(|a| apps.contains(&a))
            || t.installation_id
                .is_some_and(|i| installations.contains(&i))
    });
    tx.table_mut::<Installations>().remove_all(installations);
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
