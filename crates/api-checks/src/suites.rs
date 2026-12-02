use std::sync::Arc;

use http::StatusCode;
use hubdouble_git::{Git, ObjectData, ObjectId, RefChange};
use hubdouble_model::{
    Access, ApiError, CheckRun, CheckSuite, Conclusion, Repo, RepositorySelection, RunStatus,
    Timestamp, node_id,
};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Apps, CheckRuns, CheckSuites, Installations, Repos, Tx, TxMut};
use serde::Deserialize;
use serde_json::json;

use crate::events::{self, To};
use crate::runs::app_actor;
use crate::view::{self, View, latest, no_commit};
use crate::{app_filter, filter, leading_integer, page_object};
use crate::{preferences, pushes};

const PRIORITY: [Conclusion; 9] = [
    Conclusion::ActionRequired,
    Conclusion::Cancelled,
    Conclusion::TimedOut,
    Conclusion::Failure,
    Conclusion::StartupFailure,
    Conclusion::Stale,
    Conclusion::Success,
    Conclusion::Neutral,
    Conclusion::Skipped,
];

fn summary(runs: &[&Arc<CheckRun>]) -> (RunStatus, Option<Conclusion>) {
    if runs.is_empty() {
        (RunStatus::Queued, None)
    } else if runs.iter().all(|r| r.status == RunStatus::Completed) {
        let conclusion = PRIORITY
            .into_iter()
            .find(|c| runs.iter().any(|r| r.conclusion == Some(*c)));
        (RunStatus::Completed, conclusion)
    } else if runs.iter().all(|r| r.status == RunStatus::Queued) {
        (RunStatus::Queued, None)
    } else {
        (RunStatus::InProgress, None)
    }
}

fn branch_at(tx: &Tx, git: &Git, repo: &Repo, sha: &str) -> Option<String> {
    let refs = git.refs(tx, repo.id, "refs/heads/");
    let at = |r: &&hubdouble_git::Ref| r.target.to_string() == sha;
    let default = format!("refs/heads/{}", repo.default_branch);
    refs.iter()
        .filter(at)
        .find(|r| r.name == default)
        .or_else(|| refs.iter().find(at))
        .map(|r| r.name.trim_start_matches("refs/heads/").to_owned())
}

fn insert(
    tx: &mut TxMut<'_>,
    (repo, app): (i64, i64),
    head: (Option<String>, &str),
    (before, after): (Option<String>, Option<String>),
    now: Timestamp,
) -> Result<Arc<CheckSuite>, ApiError> {
    let id = tx.next_id();
    Ok(tx.table_mut::<CheckSuites>().insert(CheckSuite {
        id,
        node_id: node_id::entity(node_id::CHECK_SUITE, id),
        repo_id: repo,
        app_id: app,
        head_branch: head.0,
        head_sha: head.1.to_owned(),
        before,
        after,
        status: RunStatus::Queued,
        conclusion: None,
        rerequestable: true,
        created_at: now,
        updated_at: now,
    })?)
}

fn newest(tx: &Tx, repo: i64, app: i64, sha: &str) -> Option<i64> {
    tx.table::<CheckSuites>()
        .in_repo(repo)
        .filter(|s| s.app_id == app && s.head_sha == sha)
        .map(|s| s.id)
        .max()
}

/// The ID of the App's newest suite on `sha`, made when there is none.
pub fn for_run(
    tx: &mut TxMut<'_>,
    git: &Git,
    repo: &Repo,
    app: i64,
    sha: &str,
    now: Timestamp,
) -> Result<i64, ApiError> {
    if let Some(id) = newest(tx, repo.id, app, sha) {
        return Ok(id);
    }
    let branch = branch_at(tx, git, repo, sha);
    let pushed = pushes::of_commit(tx, repo.id, sha);
    Ok(insert(tx, (repo.id, app), (branch, sha), pushed, now)?.id)
}

/// Sets the suite's status and conclusion from its latest runs and emits
/// `check_suite.completed` when it has just completed.
pub fn refresh(
    tx: &mut TxMut<'_>,
    git: &Git,
    suite: i64,
    sender: i64,
    now: Timestamp,
) -> Result<(), ApiError> {
    let held = tx
        .table::<CheckSuites>()
        .get(suite)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    let (status, conclusion) = summary(&latest(tx.table::<CheckRuns>().children(suite)));
    if (status, conclusion) == (held.status, held.conclusion) {
        return Ok(());
    }
    let changed = Arc::new(CheckSuite {
        status,
        conclusion,
        updated_at: now,
        ..(*held).clone()
    });
    tx.table_mut::<CheckSuites>().replace(changed.clone())?;
    if status == RunStatus::Completed {
        events::check_suite(tx, git, &changed, ("completed", sender, To::Subscribers))?;
    }
    Ok(())
}

pub fn reset(tx: &mut TxMut<'_>, suite: i64, now: Timestamp) -> Result<Arc<CheckSuite>, ApiError> {
    let held = tx
        .table::<CheckSuites>()
        .get(suite)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    let changed = Arc::new(CheckSuite {
        status: RunStatus::Queued,
        conclusion: None,
        updated_at: now,
        ..(*held).clone()
    });
    tx.table_mut::<CheckSuites>().replace(changed.clone())?;
    Ok(changed)
}

fn first_push(tx: &mut TxMut<'_>, git: &Git, change: &RefChange) -> Result<(), ApiError> {
    let Some(new) = change
        .new
        .and_then(|id| git.peel_to_commit(tx, change.repo_id, id).ok())
    else {
        return Ok(());
    };
    let sha = new.to_string();
    let (Some(before), Some(after)) = pushes::of_commit(tx, change.repo_id, &sha) else {
        return Ok(());
    };
    let stale: Vec<Arc<CheckSuite>> = tx
        .table::<CheckSuites>()
        .in_repo(change.repo_id)
        .filter(|s| s.head_sha == sha && s.before.is_none())
        .cloned()
        .collect();
    for suite in stale {
        tx.table_mut::<CheckSuites>().replace(CheckSuite {
            before: Some(before.clone()),
            after: Some(after.clone()),
            ..(*suite).clone()
        })?;
    }
    Ok(())
}

/// GitHub makes a suite for every App with `checks: write` on the repository when a branch is
/// pushed, and asks that App alone to run its checks, unless the repository's check suite
/// preferences turn that App's automatic suites off.
pub fn pushed(tx: &mut TxMut<'_>, git: &Git, change: &RefChange) -> Result<(), ApiError> {
    pushes::record(tx, git, change)?;
    first_push(tx, git, change)?;
    let (Some(branch), Some(new)) = (change.name.strip_prefix("refs/heads/"), change.new) else {
        return Ok(());
    };
    let Some(repo) = tx.table::<Repos>().get(change.repo_id).cloned() else {
        return Ok(());
    };
    let sha = new.to_string();
    let apps = tx.table::<Apps>();
    let asked: Vec<i64> = tx
        .table::<Installations>()
        .iter()
        .filter(|i| {
            i.account_id == repo.owner_id
                && i.suspended_at.is_none()
                && (i.repository_selection == RepositorySelection::All
                    || i.repo_ids.contains(&repo.id))
                && i.permissions.get("checks") >= Some(&Access::Write)
                && apps.get(i.app_id).is_some()
        })
        .map(|i| i.app_id)
        .filter(|&app| preferences::auto_trigger(tx, repo.id, app))
        .filter(|&app| newest(tx, repo.id, app, &sha).is_none())
        .collect();
    let now = git.now();
    let pushed = pushes::of_commit(tx, repo.id, &sha);
    for app in asked {
        let suite = insert(
            tx,
            (repo.id, app),
            (Some(branch.to_owned()), &sha),
            pushed.clone(),
            now,
        )?;
        events::check_suite(
            tx,
            git,
            &suite,
            ("requested", change.sender, To::Owner(app)),
        )?;
    }
    Ok(())
}

fn rest_view<'c>(ctx: &'c Ctx<'_>) -> Result<View<'c>, ApiError> {
    View::new(ctx.tx(), ctx.git(), ctx.urls(), ctx.repo()?)
}

pub fn list_for_ref(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.id;
    let reference = ctx.param("ref")?;
    let sha = view::checked_commit(ctx.tx(), ctx.git(), repo, reference)
        .ok_or_else(|| no_commit(reference))?
        .to_string();
    let app = app_filter(ctx.query());
    let name = filter(ctx.query(), "check_name");
    let runs = ctx.tx().table::<CheckRuns>();
    let suites: Vec<_> = ctx
        .tx()
        .table::<CheckSuites>()
        .in_repo(repo)
        .filter(|s| s.head_sha == sha && app.is_none_or(|a| s.app_id == a))
        .filter(|s| name.is_none_or(|n| runs.children(s.id).any(|r| r.name == n)))
        .collect();
    let view = rest_view(ctx)?;
    page_object(ctx, "check_suites", &suites, |suite| view.suite(suite))
}

const GET_DOCS: &str = "https://docs.github.com/rest/checks/suites#get-a-check-suite";
const LIST_RUNS_DOCS: &str =
    "https://docs.github.com/rest/checks/runs#list-check-runs-in-a-check-suite";

fn find(ctx: &Ctx<'_>, docs: Option<&str>) -> Result<Arc<CheckSuite>, ApiError> {
    let segment = ctx.param("check_suite_id")?;
    if segment.is_empty() || !segment.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ApiError::not_found());
    }
    find_id(ctx, segment.parse().unwrap_or(-1), docs)
}

fn find_id(ctx: &Ctx<'_>, id: i64, docs: Option<&str>) -> Result<Arc<CheckSuite>, ApiError> {
    let repo = ctx.repo()?.id;
    ctx.tx()
        .table::<CheckSuites>()
        .get(id)
        .filter(|s| s.repo_id == repo)
        .cloned()
        .ok_or_else(|| match docs {
            Some(docs) => ApiError::not_found().with_docs(docs),
            None => ApiError::not_found(),
        })
}

fn leading_id(segment: &str) -> i64 {
    let rest = segment.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
    if rest.starts_with(char::is_whitespace) {
        0
    } else {
        leading_integer(rest)
    }
}

#[derive(Deserialize)]
struct SuiteInput {
    head_sha: String,
}

/// Answers the App's newest suite on `head_sha` with `200`, or makes one with `201`. It sends
/// no event.
pub fn create(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (app, _) = app_actor(ctx.actor())?;
    let input: SuiteInput = ctx.body()?;
    let repo = ctx.repo()?.clone();
    let head = input
        .head_sha
        .parse::<ObjectId>()
        .ok()
        .filter(|id| {
            ctx.git()
                .object(ctx.tx(), repo.id, *id)
                .is_ok_and(|o| matches!(o.data, ObjectData::Commit(_)))
        })
        .ok_or_else(|| no_commit(&input.head_sha))?;
    let sha = head.to_string();
    let now = ctx.now();
    let (tx, git) = ctx.tx_mut_and_git()?;
    let (id, status) = if let Some(id) = newest(tx, repo.id, app, &sha) {
        (id, StatusCode::OK)
    } else {
        let branch = branch_at(tx, git, &repo, &sha);
        let pushed = pushes::of_commit(tx, repo.id, &sha);
        let made = insert(tx, (repo.id, app), (branch, &sha), pushed, now)?;
        (made.id, StatusCode::CREATED)
    };
    let suite = ctx
        .tx()
        .table::<CheckSuites>()
        .get(id)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    Ok(Reply::json(&rest_view(ctx)?.suite(&suite))?.status(status))
}

/// Reads the suite whose ID leads the path segment after ASCII spaces, such as `12` in `12oops`.
pub fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let id = leading_id(ctx.param("check_suite_id")?);
    let suite = find_id(ctx, id, Some(GET_DOCS))?;
    Reply::json(&rest_view(ctx)?.suite(&suite))
}

/// Lists a suite's runs: with `filter=latest`, the default, the newest run of each name, oldest
/// first; with `filter=all`, every run, newest first.
pub fn list_runs(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let suite = find(ctx, Some(LIST_RUNS_DOCS))?;
    let query = ctx.query();
    let name = filter(query, "check_name");
    let status = filter(query, "status");
    let all = query.get("filter") == Some("all");
    let matching = ctx
        .tx()
        .table::<CheckRuns>()
        .children(suite.id)
        .filter(|run| name.is_none_or(|n| run.name == n));
    let mut runs: Vec<_> = if all {
        matching.collect()
    } else {
        latest(matching)
    };
    runs.retain(|run| status.is_none_or(|s| run.status.as_str() == s));
    if all {
        runs.sort_unstable_by_key(|run| std::cmp::Reverse(run.id));
    } else {
        runs.sort_unstable_by_key(|run| run.id);
    }
    let view = rest_view(ctx)?;
    let app = view.app(suite.app_id);
    let pulls = view.pulls(&suite.head_sha, suite.head_branch.as_deref());
    page_object(ctx, "check_runs", &runs, |run| {
        view.run_with(run, app.clone(), pulls.clone())
    })
}

pub fn rerequest(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let suite = find(ctx, None)?;
    let (app, sender) = app_actor(ctx.actor())?;
    if app != suite.app_id {
        return Err(ApiError::forbidden("Invalid app_id"));
    }
    let now = ctx.now();
    let (tx, git) = ctx.tx_mut_and_git()?;
    let suite = reset(tx, suite.id, now)?;
    events::check_suite(tx, git, &suite, ("rerequested", sender, To::Owner(app)))?;
    Ok(Reply::json(&json!({}))?.status(StatusCode::CREATED))
}
