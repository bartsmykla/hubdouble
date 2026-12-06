use std::borrow::Cow;
use std::sync::Arc;

use hubdouble_api_pulls::{Reviewer, StateEvent, StateEvents, StateKind};
use hubdouble_api_repos::DeletedRepos;
use hubdouble_auth::{Actor, Target};
use hubdouble_git::ObjectId;
use hubdouble_model::{
    ApiError, Grant, Issue, IssueState, Repo, Requirement, Scope, StateReason, Timestamp, node_id,
};
use hubdouble_render::{self as r, Urls};
use hubdouble_rest::{Ctx, PageLimit, Reply};
use hubdouble_store::{Accounts, Entity, Issues, Repos, Rows, Teams, Tx, TxMut};
use serde_json::{Map, Value, json};

use crate::comments::REPOSITORY_COMMENTS;
use crate::shared::{author, full_name, integration, issue_view, json_of};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum What {
    Closed(Option<StateReason>),
    CommitClosed {
        repo_id: i64,
        sha: ObjectId,
    },
    Reopened,
    Labeled {
        name: String,
        color: String,
    },
    Unlabeled {
        name: String,
        color: String,
    },
    Assigned(i64),
    Unassigned(i64),
    Renamed {
        from: String,
        to: String,
    },
    Merged(Option<String>),
    PullRef(&'static str),
    ReviewDismissed {
        review_id: i64,
        state: &'static str,
        message: Option<String>,
        commit: Option<String>,
    },
    Locked(Option<String>),
    Unlocked,
    Milestoned(String),
    Demilestoned(String),
    ReviewRequest {
        name: &'static str,
        reviewer: Reviewer,
    },
    AtCommit {
        name: &'static str,
        repo_id: Option<i64>,
        sha: String,
    },
}

impl What {
    fn name(&self) -> &'static str {
        match self {
            What::Closed(_) | What::CommitClosed { .. } => "closed",
            What::Reopened => "reopened",
            What::Labeled { .. } => "labeled",
            What::Unlabeled { .. } => "unlabeled",
            What::Assigned(_) => "assigned",
            What::Unassigned(_) => "unassigned",
            What::Renamed { .. } => "renamed",
            What::Merged(_) => "merged",
            What::PullRef(name)
            | What::ReviewRequest { name, .. }
            | What::AtCommit { name, .. } => name,
            What::ReviewDismissed { .. } => "review_dismissed",
            What::Locked(_) => "locked",
            What::Unlocked => "unlocked",
            What::Milestoned(_) => "milestoned",
            What::Demilestoned(_) => "demilestoned",
        }
    }

    fn prefix(&self) -> &'static str {
        match self {
            What::Closed(_) | What::CommitClosed { .. } => "CE",
            What::Reopened => "REE",
            What::Labeled { .. } => "LE",
            What::Unlabeled { .. } => "UNLE",
            What::Assigned(_) => "AE",
            What::Unassigned(_) => "UAE",
            What::Renamed { .. } => "RTE",
            What::Merged(_) => "ME",
            What::PullRef(_) | What::ReviewRequest { .. } | What::AtCommit { .. } => "",
            What::ReviewDismissed { .. } => "RDE",
            What::Locked(_) => "LOE",
            What::Unlocked => "UNLOE",
            What::Milestoned(_) => "MIE",
            What::Demilestoned(_) => "DEMIE",
        }
    }

    fn state(&self) -> Option<IssueState> {
        match self {
            What::Closed(_) | What::CommitClosed { .. } => Some(IssueState::Closed),
            What::Reopened => Some(IssueState::Open),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IssueEvent {
    pub(crate) id: i64,
    pub(crate) node_id: String,
    pub(crate) repo_id: i64,
    pub(crate) issue_id: i64,
    pub(crate) actor_id: i64,
    pub(crate) via_app: Option<i64>,
    pub(crate) what: What,
    pub(crate) created_at: Timestamp,
}

impl Entity for IssueEvent {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.issue_id)
    }
}

pub(crate) type IssueEvents = Rows<IssueEvent>;

pub(crate) fn last_state_change(tx: &Tx, issue: &Issue) -> Option<Timestamp> {
    let recorded = tx
        .try_table::<IssueEvents>()
        .into_iter()
        .flat_map(|t| t.children(issue.id))
        .filter(|e| e.what.state().is_some())
        .map(|e| e.created_at);
    let pulled = tx
        .try_table::<StateEvents>()
        .into_iter()
        .flat_map(|t| t.children(issue.id))
        .filter(|e| matches!(e.kind, StateKind::Closed | StateKind::Reopened))
        .map(|e| e.created_at);
    recorded.chain(pulled).chain(issue.closed_at).max()
}

pub(crate) fn changed_state(tx: &Tx, issue: &Issue, user: i64) -> bool {
    let recorded = tx
        .try_table::<IssueEvents>()
        .into_iter()
        .flat_map(|t| t.children(issue.id))
        .any(|e| e.actor_id == user && e.what.state().is_some());
    let pulled = || {
        tx.try_table::<StateEvents>()
            .into_iter()
            .flat_map(|t| t.children(issue.id))
            .any(|e| {
                e.actor_id == user && matches!(e.kind, StateKind::Closed | StateKind::Reopened)
            })
    };
    let merged = || issue.pull.as_ref().and_then(|p| p.merged_by) == Some(user);
    recorded || pulled() || merged()
}

pub(crate) fn record(
    tx: &mut TxMut<'_>,
    issue: &Issue,
    actor_id: i64,
    via_app: Option<i64>,
    what: What,
    at: Timestamp,
) -> Result<(), ApiError> {
    let id = tx.next_id();
    tx.table_mut::<IssueEvents>().insert(IssueEvent {
        id,
        node_id: node_id::entity(what.prefix(), id),
        repo_id: issue.repo_id,
        issue_id: issue.id,
        actor_id,
        via_app,
        what,
        created_at: at,
    })?;
    Ok(())
}

#[derive(Clone)]
enum Listed<'t> {
    Recorded(&'t Arc<IssueEvent>),
    Pulled(&'t Arc<StateEvent>),
    Made(Arc<IssueEvent>),
}

impl Listed<'_> {
    fn id(&self) -> i64 {
        match self {
            Listed::Recorded(e) => e.id,
            Listed::Pulled(e) => e.id,
            Listed::Made(e) => e.id,
        }
    }

    fn created_at(&self) -> Timestamp {
        match self {
            Listed::Recorded(e) => e.created_at,
            Listed::Pulled(e) => e.created_at,
            Listed::Made(e) => e.created_at,
        }
    }

    fn state(&self) -> Option<IssueState> {
        match self {
            Listed::Recorded(e) => e.what.state(),
            Listed::Made(e) => e.what.state(),
            Listed::Pulled(e) => match e.kind {
                StateKind::Closed => Some(IssueState::Closed),
                StateKind::Reopened => Some(IssueState::Open),
                _ => None,
            },
        }
    }

    fn merged(&self) -> bool {
        match self {
            Listed::Recorded(e) => matches!(e.what, What::Merged(_)),
            Listed::Made(e) => matches!(e.what, What::Merged(_)),
            Listed::Pulled(_) => false,
        }
    }

    fn event(&self) -> Cow<'_, IssueEvent> {
        match self {
            Listed::Recorded(e) => Cow::Borrowed(e),
            Listed::Made(e) => Cow::Borrowed(e),
            Listed::Pulled(e) => Cow::Owned(pull_event(e)),
        }
    }
}

fn synthesized(issue: &Issue, recorded: &[Listed<'_>]) -> Vec<IssueEvent> {
    let make = |id: i64, actor_id: i64, what: What, created_at: Timestamp| IssueEvent {
        id,
        node_id: node_id::entity(what.prefix(), id),
        repo_id: issue.repo_id,
        issue_id: issue.id,
        actor_id,
        via_app: None,
        what,
        created_at,
    };
    let mut out = Vec::new();
    if let Some(p) = &issue.pull
        && let Some(at) = p.merged_at
        && !recorded.iter().any(Listed::merged)
    {
        out.push(make(
            p.id,
            p.merged_by.unwrap_or(issue.user_id),
            What::Merged(p.merge_commit_sha.clone()),
            at,
        ));
    }
    let last = recorded
        .iter()
        .rev()
        .find_map(Listed::state)
        .unwrap_or(IssueState::Open);
    if last != issue.state {
        let actor = issue.closed_by.unwrap_or(issue.user_id);
        out.push(match issue.state {
            IssueState::Closed => make(
                issue.id,
                actor,
                What::Closed(issue.state_reason),
                issue.closed_at.unwrap_or(issue.updated_at),
            ),
            IssueState::Open => make(issue.id, actor, What::Reopened, issue.updated_at),
        });
    }
    out
}

fn pull_event(e: &Arc<StateEvent>) -> IssueEvent {
    IssueEvent {
        id: e.id,
        node_id: e.node_id.clone(),
        repo_id: e.repo_id,
        issue_id: e.issue_id,
        actor_id: e.actor_id,
        via_app: e.via_app,
        what: match &e.kind {
            StateKind::Reopened => What::Reopened,
            StateKind::Closed => What::Closed(None),
            StateKind::Renamed { from, to } => What::Renamed {
                from: from.clone(),
                to: to.clone(),
            },
            StateKind::ReviewDismissed {
                review_id,
                state,
                message,
                commit,
            } => What::ReviewDismissed {
                review_id: *review_id,
                state,
                message: message.clone(),
                commit: commit.clone(),
            },
            StateKind::ReviewRequested(reviewer) | StateKind::ReviewRequestRemoved(reviewer) => {
                What::ReviewRequest {
                    name: e.kind.name(),
                    reviewer: *reviewer,
                }
            }
            StateKind::HeadRefForcePushed { commit, repo_id } => What::AtCommit {
                name: e.kind.name(),
                repo_id: *repo_id,
                sha: commit.clone(),
            },
            StateKind::Referenced { commit, repo_id } => What::AtCommit {
                name: e.kind.name(),
                repo_id: Some(*repo_id),
                sha: commit.clone(),
            },
            other => What::PullRef(other.name()),
        },
        created_at: e.created_at,
    }
}

fn events_of<'t>(tx: &'t Tx, issue: &Issue) -> Vec<Listed<'t>> {
    let mut events: Vec<Listed<'t>> = tx
        .table::<IssueEvents>()
        .children(issue.id)
        .map(Listed::Recorded)
        .chain(
            tx.table::<StateEvents>()
                .children(issue.id)
                .map(Listed::Pulled),
        )
        .collect();
    events.sort_by_key(|e| (e.created_at(), e.id()));
    let extra = synthesized(issue, &events);
    events.extend(extra.into_iter().map(|e| Listed::Made(Arc::new(e))));
    events.sort_by_key(Listed::created_at);
    events
}

struct Render<'a> {
    tx: &'a Tx,
    urls: &'a Urls,
    actor: &'a Actor,
    repo: &'a Repo,
    full: String,
}

impl<'a> Render<'a> {
    fn new(ctx: &'a Ctx<'_>, repo: &'a Repo) -> Render<'a> {
        let tx = ctx.tx();
        Render {
            tx,
            urls: ctx.urls(),
            actor: ctx.actor(),
            repo,
            full: full_name(tx, repo),
        }
    }

    fn event(&self, e: &IssueEvent, issue: Option<&Issue>) -> Value {
        let Render {
            tx,
            urls,
            actor,
            repo,
            ref full,
        } = *self;
        let (commit_id, commit_url) = match &e.what {
            What::Merged(Some(sha))
            | What::AtCommit {
                repo_id: None, sha, ..
            } => commit_in(tx, urls, actor, repo.id, sha),
            What::AtCommit {
                repo_id: Some(repo_id),
                sha,
                ..
            } => commit_in(tx, urls, actor, *repo_id, sha),
            What::CommitClosed { repo_id, sha } => commit_in(tx, urls, actor, *repo_id, sha),
            _ => (None, None),
        };
        let mut v = Map::with_capacity(12);
        v.insert("id".to_owned(), Value::from(e.id));
        v.insert("node_id".to_owned(), Value::from(e.node_id.as_str()));
        v.insert(
            "url".to_owned(),
            Value::from(format!("{}/repos/{full}/issues/events/{}", urls.api, e.id)),
        );
        v.insert("actor".to_owned(), json_of(&author(tx, urls, e.actor_id)));
        v.insert("event".to_owned(), Value::from(e.what.name()));
        v.insert("commit_url".to_owned(), Value::from(commit_url));
        v.insert("commit_id".to_owned(), Value::from(commit_id));
        v.insert("created_at".to_owned(), json_of(&e.created_at));
        v.insert(
            "performed_via_github_app".to_owned(),
            json_of(&integration(tx, urls, e.via_app)),
        );
        for (k, value) in fields_of(tx, urls, e) {
            v.insert(k.to_owned(), value);
        }
        if let Some(issue) = issue {
            let mut i = json_of(&issue_view(tx, urls, repo, full, issue));
            if let Some(members) = i.as_object_mut() {
                members.remove("closed_by");
            }
            v.insert("issue".to_owned(), i);
        }
        Value::Object(v)
    }
}

fn issue_by_number(ctx: &Ctx<'_>, repo: &Repo) -> Result<Arc<Issue>, ApiError> {
    ctx.tx()
        .table::<Issues>()
        .by_number(repo.id, ctx.param_i64("issue_number")?)
        .cloned()
        .ok_or_else(ApiError::not_found)
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let issue = issue_by_number(ctx, &repo)?;
    let events = events_of(ctx.tx(), &issue);
    let render = Render::new(ctx, &repo);
    ctx.page(&events, |e| render.event(&e.event(), None))
}

const REPOSITORY_EVENTS: PageLimit = REPOSITORY_COMMENTS;

fn is_synthesized(e: &Listed<'_>, issue: &Issue) -> bool {
    let id = e.id();
    id == issue.id || issue.pull.as_ref().is_some_and(|p| p.id == id)
}

type Rank = (i64, usize);

type RankedEvent<'t> = (Listed<'t>, Rank, &'t Arc<Issue>);

fn ranked<'t>(tx: &'t Tx, issue: &'t Arc<Issue>) -> Vec<RankedEvent<'t>> {
    let mut anchor: Option<(Timestamp, i64)> = None;
    events_of(tx, issue)
        .into_iter()
        .enumerate()
        .map(|(at, e)| {
            let rank = if is_synthesized(&e, issue) {
                let last = anchor.filter(|(second, _)| *second == e.created_at());
                (last.map_or(0, |(_, id)| id), at + 1)
            } else {
                anchor = Some((e.created_at(), e.id()));
                (e.id(), 0)
            };
            (e, rank, issue)
        })
        .collect()
}

/// The events of every issue and pull request of the repository, newest first. Events of one
/// second follow their IDs, which grow in creation order; a merge or state change that no
/// recorded event holds follows the last recorded event of its issue in that second.
pub(crate) fn list_for_repo(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let page = ctx.page_params_within(&REPOSITORY_EVENTS)?;
    let tx = ctx.tx();
    let mut events: Vec<RankedEvent<'_>> = tx
        .table::<Issues>()
        .in_repo(repo.id)
        .flat_map(|issue| ranked(tx, issue))
        .collect();
    let newest_first =
        |(e, rank, issue): &RankedEvent<'_>| std::cmp::Reverse((e.created_at(), *rank, issue.id));
    let shown = page.page.saturating_mul(page.per_page).min(events.len());
    if shown < events.len() {
        events.select_nth_unstable_by_key(shown, newest_first);
    }
    events[..shown].sort_unstable_by_key(newest_first);
    let render = Render::new(ctx, &repo);
    ctx.page_within(&REPOSITORY_EVENTS, &events, |(e, _, issue)| {
        render.event(&e.event(), Some(issue))
    })
}

/// One event of the repository: a recorded event, a pull request's state event, or the merge
/// or state change of an issue that no recorded event holds.
pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let id = ctx.param_i64("event_id")?;
    let tx = ctx.tx();
    let issues = tx.table::<Issues>();
    let stored = tx.table::<IssueEvents>().get(id).cloned().or_else(|| {
        tx.table::<StateEvents>()
            .get(id)
            .map(|e| Arc::new(pull_event(e)))
    });
    let in_repo = |i: &&Arc<Issue>| i.repo_id == repo.id;
    let (event, issue) = match stored {
        Some(e) => {
            let issue = issues
                .get(e.issue_id)
                .filter(in_repo)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            (e, issue)
        }
        None => [issues.get(id), issues.by_alt_id(id)]
            .into_iter()
            .flatten()
            .filter(in_repo)
            .find_map(|issue| {
                let e = events_of(tx, issue).into_iter().find(|e| e.id() == id)?;
                Some((Arc::new(e.event().into_owned()), Arc::clone(issue)))
            })
            .ok_or_else(ApiError::not_found)?,
    };
    Ok(
        Reply::json(&Render::new(ctx, &repo).event(&event, Some(&issue)))?
            .modified(event.created_at),
    )
}

fn fields_of(tx: &Tx, urls: &Urls, e: &IssueEvent) -> Vec<(&'static str, Value)> {
    match &e.what {
        What::Labeled { name, color } | What::Unlabeled { name, color } => vec![
            ("label", json!({"name": name, "color": color})),
            ("intent", Value::Null),
        ],
        What::Assigned(id) => vec![
            ("assignee", json_of(&author(tx, urls, *id))),
            ("assigner", json_of(&author(tx, urls, e.actor_id))),
            ("intent", Value::Null),
        ],
        What::Unassigned(id) => vec![
            ("assignee", json_of(&author(tx, urls, *id))),
            ("assigner", json_of(&author(tx, urls, e.actor_id))),
        ],
        What::Renamed { from, to } => vec![("rename", json!({"from": from, "to": to}))],
        What::Closed(reason) => vec![
            (
                "state_reason",
                json!(
                    reason
                        .filter(|r| *r != StateReason::Completed)
                        .map(StateReason::as_str)
                ),
            ),
            ("intent", Value::Null),
        ],
        What::CommitClosed { .. } => {
            vec![("state_reason", Value::Null), ("intent", Value::Null)]
        }
        What::Reopened => vec![("state_reason", json!("reopened"))],
        What::Locked(reason) => vec![("lock_reason", json!(reason))],
        What::Milestoned(title) | What::Demilestoned(title) => {
            vec![("milestone", json!({"title": title}))]
        }
        What::Merged(_) | What::PullRef(_) | What::Unlocked | What::AtCommit { .. } => vec![],
        What::ReviewRequest { reviewer, .. } => vec![
            ("review_requester", json_of(&author(tx, urls, e.actor_id))),
            match reviewer {
                Reviewer::User(id) => ("requested_reviewer", json_of(&author(tx, urls, *id))),
                Reviewer::Team(id) => ("requested_team", json_of(&team(tx, urls, *id))),
            },
        ],
        What::ReviewDismissed {
            review_id,
            state,
            message,
            commit,
        } => {
            let mut review = json!({
                "state": state,
                "review_id": review_id,
                "dismissal_message": message,
            });
            if let Some(commit) = commit {
                review["dismissal_commit_id"] = json!(commit);
            }
            vec![("dismissed_review", review)]
        }
    }
}

fn commit_in(
    tx: &Tx,
    urls: &Urls,
    actor: &Actor,
    repo_id: i64,
    sha: impl std::fmt::Display,
) -> (Option<String>, Option<String>) {
    let full = match tx.table::<Repos>().get(repo_id) {
        Some(repo)
            if hubdouble_auth::authorize(tx, actor, &READ_COMMIT, Target::Repo(repo)).is_ok() =>
        {
            full_name(tx, repo)
        }
        Some(_) => return (None, None),
        None => match tx.table::<DeletedRepos>().name(repo_id) {
            Some(name) => name.to_owned(),
            None => return (None, None),
        },
    };
    (
        Some(sha.to_string()),
        Some(format!("{}/repos/{full}/commits/{sha}", urls.api)),
    )
}

const READ_COMMIT: Requirement = Requirement {
    any_of: &[Grant::read("contents")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

fn team(tx: &Tx, urls: &Urls, id: i64) -> Option<r::Team> {
    let teams = tx.table::<Teams>();
    let team = teams.get(id)?;
    let org = tx.table::<Accounts>().get(team.org_id)?;
    let parent = team.parent_id.and_then(|id| teams.get(id)).map(Arc::as_ref);
    Some(r::Team::new(urls, team, org, parent))
}
