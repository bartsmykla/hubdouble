use std::sync::Arc;

use hubdouble_auth::Actor;
use hubdouble_git::Git;
use hubdouble_model::{
    ApiError, Issue, IssueState, Label, Repo, RepoRole, StateReason, Timestamp, node_id,
};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Counters, IssueComments, Issues, Labels, Tx, TxMut};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::cursor::{self, Keyed};
use crate::events::{self, What};
use crate::milestones::{self, IssueMilestones, Milestone, Milestones};
use crate::shared::{
    Subject, Who, changed_from, created, emit_issue, emit_subject, full_name, invalid,
    invalid_value, issue_view, label_view, labels_of, payload_urls, subject, to_value, user, who,
};

const LIST_DOCS: &str = "https://docs.github.com/v3/issues/#list-issues";
const REPOSITORY_ISSUES_DOCS: &str =
    "https://docs.github.com/rest/issues/issues#list-repository-issues";
pub(crate) const DEFAULT_TYPES: [&str; 3] = ["Task", "Bug", "Feature"];
const LOCAL_EPOCH: Timestamp = Timestamp(8 * 3600);

#[derive(Deserialize)]
#[serde(untagged)]
enum LabelName {
    Name(String),
    Object { name: String },
}

impl LabelName {
    fn into_name(self) -> String {
        match self {
            LabelName::Name(n) | LabelName::Object { name: n } => n,
        }
    }
}

pub(crate) fn label_names(v: Value) -> Result<Vec<String>, ApiError> {
    serde_json::from_value::<Vec<LabelName>>(v)
        .map(|names| names.into_iter().map(LabelName::into_name).collect())
        .map_err(|_| invalid("Issue", "labels", "invalid"))
}

pub(crate) fn issue_by_number(tx: &Tx, repo: &Repo, number: i64) -> Result<Arc<Issue>, ApiError> {
    tx.table::<Issues>()
        .by_number(repo.id, number)
        .cloned()
        .ok_or_else(ApiError::not_found)
}

#[derive(Deserialize)]
struct Lock {
    lock_reason: Option<String>,
}

const LOCK_REASONS: [&str; 4] = ["off-topic", "too heated", "resolved", "spam"];

pub(crate) fn lock(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let reason = if ctx.raw_body().is_empty() {
        None
    } else {
        ctx.body::<Lock>()?.lock_reason
    };
    if let Some(r) = reason.as_deref()
        && !LOCK_REASONS.contains(&r)
    {
        return Err(invalid_value("Issue", "lock_reason", r));
    }
    set_lock(ctx, reason, true)
}

pub(crate) fn unlock(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    set_lock(ctx, None, false)
}

fn set_lock(ctx: &mut Ctx<'_>, reason: Option<String>, locked: bool) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let number = ctx.param_i64("issue_number")?;
    let who = who(ctx, &repo)?;
    if !who.can(RepoRole::Write) {
        return Err(ApiError::forbidden("Must have push access to repository."));
    }
    let now = ctx.now();
    let (tx, git) = ctx.tx_mut_and_git()?;
    let old = issue_by_number(tx, &repo, number)?;
    if old.locked == locked && old.active_lock_reason == reason {
        return Ok(Reply::empty());
    }
    let mut issue = Issue::clone(&old);
    issue.locked = locked;
    issue.active_lock_reason.clone_from(&reason);
    let issue = Arc::new(issue);
    tx.table_mut::<Issues>().replace(issue.clone())?;
    let (what, action) = if locked {
        (What::Locked(reason), "locked")
    } else {
        (What::Unlocked, "unlocked")
    };
    events::record(tx, &issue, who.account.id, who.via_app, what, now)?;
    emit_issue(tx, git, &repo, &issue, action, who.account.id, Vec::new())?;
    Ok(Reply::empty())
}

fn assignee_ids(
    tx: &Tx,
    repo: &Repo,
    issue: Option<&Issue>,
    logins: &[String],
) -> Result<Vec<i64>, ApiError> {
    let mut ids = Vec::with_capacity(logins.len());
    for login in logins {
        let id = match issue {
            Some(issue) => crate::assignees::assignable_to(tx, repo, issue, login),
            None => crate::assignees::assignable(tx, repo, login),
        }
        .ok_or_else(|| invalid("Issue", "assignees", "invalid"))?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids.truncate(crate::assignees::MOST_ASSIGNEES);
    Ok(ids)
}

fn label_extra(
    tx: &Tx,
    repo: &Repo,
    label: &Label,
) -> Result<Vec<(&'static str, Value)>, ApiError> {
    let urls = payload_urls(tx);
    Ok(vec![(
        "label",
        to_value(&label_view(&urls, &full_name(tx, repo), label))?,
    )])
}

fn assignee_extra(tx: &Tx, id: i64) -> Result<Vec<(&'static str, Value)>, ApiError> {
    Ok(vec![(
        "assignee",
        to_value(&user(tx, &payload_urls(tx), id))?,
    )])
}

fn what_label(l: &Label, added: bool) -> What {
    let (name, color) = (l.name.clone(), l.color.clone());
    if added {
        What::Labeled { name, color }
    } else {
        What::Unlabeled { name, color }
    }
}

pub(crate) struct Change<'a> {
    repo: &'a Repo,
    who: &'a Who,
    git: &'a Git,
    now: Timestamp,
    subject: Option<Subject>,
}

impl<'a> Change<'a> {
    pub(crate) fn new(repo: &'a Repo, who: &'a Who, git: &'a Git, now: Timestamp) -> Self {
        Self {
            repo,
            who,
            git,
            now,
            subject: None,
        }
    }

    fn emit(
        &mut self,
        tx: &mut TxMut<'_>,
        issue: &Issue,
        action: &'static str,
        extra: Vec<(&'static str, Value)>,
    ) -> Result<(), ApiError> {
        let subject = match self.subject.take() {
            Some(subject) => subject,
            None => subject(tx, self.git, self.repo, issue)?,
        };
        emit_subject(tx, self.repo, &subject, action, self.who.account.id, extra);
        self.subject = Some(subject);
        Ok(())
    }

    fn state(&mut self, tx: &mut TxMut<'_>, issue: &Issue, to: IssueState) -> Result<(), ApiError> {
        let (what, action) = match to {
            IssueState::Closed => (What::Closed(issue.state_reason), "closed"),
            IssueState::Open => (What::Reopened, "reopened"),
        };
        let sender = self.who.account.id;
        if to == IssueState::Open && issue.pull.is_some() {
            self.subject = None;
            return hubdouble_api_pulls::reopened(tx, self.git, issue, sender, self.who.via_app);
        }
        events::record(tx, issue, sender, self.who.via_app, what, self.now)?;
        self.subject = None;
        self.emit(tx, issue, action, Vec::new())
    }

    fn milestone(
        &mut self,
        tx: &mut TxMut<'_>,
        issue: &Issue,
        milestone: &Milestone,
        added: bool,
    ) -> Result<(), ApiError> {
        let (what, action) = if added {
            (What::Milestoned(milestone.title.clone()), "milestoned")
        } else {
            (What::Demilestoned(milestone.title.clone()), "demilestoned")
        };
        events::record(
            tx,
            issue,
            self.who.account.id,
            self.who.via_app,
            what,
            self.now,
        )?;
        let current = tx.table::<Milestones>().get(milestone.id).cloned();
        let extra = vec![(
            "milestone",
            milestones::payload(tx, self.repo, current.as_deref().unwrap_or(milestone))?,
        )];
        self.emit(tx, issue, action, extra)
    }

    fn milestones(
        &mut self,
        tx: &mut TxMut<'_>,
        issue: &Issue,
        moved: Option<&Moved>,
    ) -> Result<(), ApiError> {
        let Some((from, to)) = moved else {
            return Ok(());
        };
        if let Some(from) = from {
            self.subject = None;
            if issue.pull.is_some() {
                self.milestone(tx, issue, from, false)?;
                milestones::assign(tx, issue, None, self.now)?;
            } else {
                milestones::assign(tx, issue, None, self.now)?;
                self.milestone(tx, issue, from, false)?;
            }
        }
        if let Some(to) = to {
            milestones::assign(tx, issue, Some(to.id), self.now)?;
            self.subject = None;
            self.milestone(tx, issue, to, true)?;
        }
        self.subject = None;
        Ok(())
    }

    pub(crate) fn labels(
        &mut self,
        tx: &mut TxMut<'_>,
        issue: &Issue,
        labels: &[i64],
        added: bool,
    ) -> Result<(), ApiError> {
        for id in labels {
            let Some(label) = tx.table::<Labels>().get(*id).cloned() else {
                continue;
            };
            let at = self.now;
            events::record(
                tx,
                issue,
                self.who.account.id,
                self.who.via_app,
                what_label(&label, added),
                at,
            )?;
            let extra = label_extra(tx, self.repo, &label)?;
            let action = if added { "labeled" } else { "unlabeled" };
            self.emit(tx, issue, action, extra)?;
        }
        Ok(())
    }

    pub(crate) fn assignees(
        &mut self,
        tx: &mut TxMut<'_>,
        issue: &Issue,
        ids: &[i64],
        added: bool,
    ) -> Result<(), ApiError> {
        for id in ids {
            let what = if added {
                What::Assigned(*id)
            } else {
                What::Unassigned(*id)
            };
            events::record(
                tx,
                issue,
                self.who.account.id,
                self.who.via_app,
                what,
                self.now,
            )?;
            let extra = assignee_extra(tx, *id)?;
            let action = if added { "assigned" } else { "unassigned" };
            self.emit(tx, issue, action, extra)?;
        }
        Ok(())
    }
}

type Moved = (Option<Arc<Milestone>>, Option<Arc<Milestone>>);

fn moved(tx: &Tx, issue_id: i64, to: Option<Arc<Milestone>>) -> Option<Moved> {
    let from = milestones::of_issue(tx, issue_id).cloned();
    let same = from.as_ref().map(|m| m.id) == to.as_ref().map(|m| m.id);
    (!same).then_some((from, to))
}

pub(crate) fn view_reply(
    tx: &Tx,
    ctx_urls: &hubdouble_render::Urls,
    repo: &Repo,
    issue: &Issue,
) -> Result<Reply, ApiError> {
    Reply::json(&issue_view(tx, ctx_urls, repo, &full_name(tx, repo), issue))
}

fn sorted(tx: &Tx, issues: Vec<Arc<Issue>>, sort: &str, ascending: bool) -> Vec<Keyed<Arc<Issue>>> {
    let comments = tx.table::<IssueComments>();
    let millis = |t: Timestamp| u64::try_from(t.unix()).unwrap_or(0).saturating_mul(1000);
    let mut keyed: Vec<Keyed<Arc<Issue>>> = issues
        .into_iter()
        .map(|i| Keyed {
            key: match sort {
                "updated" => millis(i.updated_at),
                "comments" => u64::try_from(comments.children(i.id).count()).unwrap_or(u64::MAX),
                _ => millis(i.created_at),
            },
            id: u64::try_from(i.id).unwrap_or(0),
            item: i,
        })
        .collect();
    keyed.sort_by_key(|e| (e.key, e.id));
    if !ascending {
        keyed.reverse();
    }
    keyed
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let q = ctx.query();
    let refuse =
        |field: &str, value: &str| invalid_value("Issue", field, value).with_docs(LIST_DOCS);
    let state = match q.get("state").unwrap_or("open") {
        "open" => Some(IssueState::Open),
        "closed" => Some(IssueState::Closed),
        "all" => None,
        other => return Err(refuse("state", other)),
    };
    let tx = ctx.tx();
    let accounts = tx.table::<Accounts>();
    let milestone = q
        .get("milestone")
        .map(|m| milestones::Wanted::parse(tx, &repo, m).ok_or_else(|| refuse("milestone", m)))
        .transpose()?;
    let in_milestone = tx.table::<IssueMilestones>();
    let assignee = q.get("assignee");
    let assignee_id = match assignee {
        None | Some("none" | "*") => None,
        Some(login) => Some(
            accounts
                .by_login(login)
                .ok_or_else(|| refuse("assignee", login))?
                .id,
        ),
    };
    let any_type = match q.get("type") {
        None | Some("none") => false,
        Some(t) if t == "*" || DEFAULT_TYPES.iter().any(|d| d.eq_ignore_ascii_case(t)) => true,
        Some(other) => return Err(refuse("type", other)),
    };
    let since = match q.get("since") {
        Some("") => {
            return Err(ApiError::unprocessable("Invalid datetime for since").with_docs(LIST_DOCS));
        }
        _ => ctx.since(REPOSITORY_ISSUES_DOCS)?.map(|s| s.at),
    };
    let mut wanted_labels = Vec::new();
    let mut unknown = false;
    for name in q
        .get("labels")
        .into_iter()
        .flat_map(|l| l.split(','))
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        match tx.table::<Labels>().by_name(repo.id, name) {
            Some(l) => wanted_labels.push(l.id),
            None => unknown = true,
        }
    }
    let creator = q
        .get("creator")
        .map(|login| accounts.by_login(login).map(|a| a.id));
    let before_local_epoch = since.is_some_and(|s| s < LOCAL_EPOCH);
    let issues: Vec<Arc<Issue>> = if unknown || any_type || before_local_epoch {
        Vec::new()
    } else {
        tx.table::<Issues>()
            .in_repo(repo.id)
            .filter(|i| state.is_none_or(|s| i.state == s))
            .filter(|i| {
                milestone
                    .as_ref()
                    .is_none_or(|m| m.keeps(in_milestone, i.id))
            })
            .filter(|i| wanted_labels.iter().all(|l| i.label_ids.contains(l)))
            .filter(|i| since.is_none_or(|s| i.updated_at >= s))
            .filter(|i| creator.is_none_or(|c| c == Some(i.user_id)))
            .filter(|i| match (assignee, assignee_id) {
                (Some("none"), _) => i.assignee_ids.is_empty(),
                (Some("*"), _) => !i.assignee_ids.is_empty(),
                (_, Some(id)) => i.assignee_ids.contains(&id),
                _ => true,
            })
            .cloned()
            .collect()
    };
    let ascending = q.get("direction") == Some("asc");
    let keyed = sorted(tx, issues, q.get("sort").unwrap_or("created"), ascending);
    let urls = ctx.urls();
    let full = full_name(tx, &repo);
    let base = format!("{}/repositories/{}/issues", urls.api, repo.id);
    cursor::page(ctx, &base, !ascending, &keyed, |i| {
        issue_view(tx, urls, &repo, &full, i)
    })
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let issue = issue_by_number(ctx.tx(), &repo, ctx.param_i64("issue_number")?)?;
    let changed = milestones::changed(ctx.tx(), issue.id)
        .map_or(issue.updated_at, |at| at.max(issue.updated_at));
    Ok(view_reply(ctx.tx(), ctx.urls(), &repo, &issue)?.modified(changed))
}

#[derive(Deserialize)]
struct NewIssue {
    title: Option<Value>,
    body: Option<String>,
    assignee: Option<String>,
    #[serde(default)]
    assignees: Vec<String>,
    labels: Option<Value>,
    milestone: Option<Value>,
}

fn too_long_body() -> ApiError {
    ApiError::body_too_long("Issue", "custom", "body", "body")
}

fn title_of(v: Option<&Value>) -> Result<Option<String>, ApiError> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.clone())),
        Some(Value::Number(n)) => Ok(Some(n.to_string())),
        Some(_) => Err(invalid("Issue", "title", "invalid")),
    }
}

pub(crate) fn create(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let input: NewIssue = ctx.body()?;
    let repo = ctx.repo()?.clone();
    if !repo.has_issues {
        return Err(ApiError::new(410, "Issues are disabled for this repo"));
    }
    let title = title_of(input.title.as_ref())?
        .ok_or_else(|| invalid("Issue", "title", "missing_field"))?;
    if input
        .body
        .as_deref()
        .is_some_and(hubdouble_model::body_too_long)
    {
        return Err(too_long_body());
    }
    let who = who(ctx, &repo)?;
    let mut logins = input.assignees;
    logins.extend(input.assignee);
    let names = input
        .labels
        .map(label_names)
        .transpose()?
        .unwrap_or_default();
    let urls = ctx.urls().clone();
    let now = ctx.now();
    let (tx, git) = ctx.tx_mut_and_git()?;
    let (assignees, labels, milestone) = if who.can(RepoRole::Write) {
        let assignees = assignee_ids(tx, &repo, None, &logins)?;
        let milestone = match &input.milestone {
            Some(value) => milestones::named(tx, &repo, value)?,
            None => None,
        };
        let labels = crate::labels::ensure(tx, &repo, who.account.id, &names)?;
        (assignees, labels.iter().map(|l| l.id).collect(), milestone)
    } else {
        (Vec::new(), Vec::new(), None)
    };
    let id = tx.next_id();
    let number = tx.table_mut::<Counters>().next_number(repo.id);
    let issue = tx.table_mut::<Issues>().insert(Issue {
        id,
        node_id: node_id::entity(node_id::ISSUE, id),
        repo_id: repo.id,
        number,
        title,
        body: input.body,
        user_id: who.account.id,
        state: IssueState::Open,
        state_reason: None,
        locked: false,
        active_lock_reason: None,
        label_ids: labels,
        assignee_ids: assignees,
        closed_by: None,
        created_at: now,
        updated_at: now,
        closed_at: None,
        last_edited_at: None,
        pull: None,
    })?;
    if let Some(to) = &milestone {
        milestones::assign(tx, &issue, Some(to.id), now)?;
    }
    let mut change = Change::new(&repo, &who, git, now);
    change.emit(tx, &issue, "opened", Vec::new())?;
    let author = who.account.id;
    hubdouble_api_pulls::record_mentions(tx, &issue, author, (None, issue.body.as_deref()), now)?;
    change.labels(tx, &issue, &issue.label_ids, true)?;
    change.assignees(tx, &issue, &issue.assignee_ids, true)?;
    if let Some(to) = &milestone {
        change.milestone(tx, &issue, to, true)?;
    }
    let view = issue_view(tx, &urls, &repo, &full_name(tx, &repo), &issue);
    created(&view, &view.url)
}

fn diff(old: &[i64], new: &[i64]) -> (Vec<i64>, Vec<i64>) {
    let added = new.iter().filter(|id| !old.contains(id)).copied().collect();
    let removed = old.iter().filter(|id| !new.contains(id)).copied().collect();
    (added, removed)
}

struct Edit {
    title: Option<String>,
    #[expect(
        clippy::option_option,
        reason = "an absent body stays, a null body clears it"
    )]
    body: Option<Option<String>>,
    state: Option<IssueState>,
    reason: Option<StateReason>,
    labels: Option<Vec<String>>,
    assignees: Option<Vec<String>>,
    milestone: Option<Value>,
}

fn rest_enum<T>(
    input: &Map<String, Value>,
    field: &str,
    parse: fn(&str) -> Option<T>,
) -> Result<Option<T>, ApiError> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => parse(s)
            .map(Some)
            .ok_or_else(|| invalid("Issue", field, "invalid")),
        Some(_) => Err(invalid("Issue", field, "invalid")),
    }
}

impl Edit {
    fn parse(input: &Map<String, Value>) -> Result<Edit, ApiError> {
        let body = match input.get("body") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(s)) if hubdouble_model::body_too_long(s) => {
                return Err(too_long_body());
            }
            Some(Value::String(s)) => Some(Some(s.clone())),
            Some(_) => return Err(invalid("Issue", "body", "invalid")),
        };
        let labels = match input.get("labels") {
            None | Some(Value::Null) => None,
            Some(v) => Some(label_names(v.clone())?),
        };
        let assignees = match (input.get("assignees"), input.get("assignee")) {
            (Some(v), _) if !v.is_null() => Some(
                serde_json::from_value(v.clone())
                    .map_err(|_| invalid("Issue", "assignees", "invalid"))?,
            ),
            (_, Some(Value::String(s))) => Some(vec![s.clone()]),
            (_, Some(Value::Null)) => Some(Vec::new()),
            _ => None,
        };
        Ok(Edit {
            title: title_of(input.get("title"))?,
            body,
            state: rest_enum(input, "state", IssueState::from_rest)?,
            reason: rest_enum(input, "state_reason", StateReason::from_rest)?,
            labels,
            assignees,
            milestone: input.get("milestone").cloned(),
        })
    }
}

pub(crate) fn apply_state(
    issue: &mut Issue,
    to: Option<IssueState>,
    reason: Option<StateReason>,
    by: i64,
    now: Timestamp,
) {
    match to {
        Some(IssueState::Closed) => {
            issue.state = IssueState::Closed;
            issue.state_reason = Some(reason.unwrap_or(StateReason::Completed));
            issue.closed_at = Some(now);
            issue.closed_by = Some(by);
        }
        Some(IssueState::Open) => {
            issue.state = IssueState::Open;
            issue.state_reason = Some(StateReason::Reopened);
            issue.closed_at = None;
            issue.closed_by = None;
        }
        None => {
            if let Some(r) = reason.filter(|_| issue.state == IssueState::Closed) {
                issue.state_reason = Some(r);
            }
        }
    }
    if issue.pull.is_some() {
        issue.state_reason = None;
    }
}

type Ordered = (Map<String, Value>, Option<IssueState>, Option<ApiError>);

#[expect(
    clippy::option_option,
    reason = "an absent body stays, a null body clears it"
)]
fn in_order(
    tx: &Tx,
    (git, actor): (&Git, &Actor),
    issue: &mut Issue,
    (title, body): (Option<String>, Option<Option<String>>),
    state: Option<IssueState>,
) -> Result<Ordered, ApiError> {
    let mut changes = Map::new();
    if let Some(b) = body.filter(|b| *b != issue.body) {
        let from = std::mem::replace(&mut issue.body, b);
        changes.insert("body".to_owned(), Value::from(from.unwrap_or_default()));
    }
    let mut to = state.filter(|s| *s != issue.state);
    let mut refusal = None;
    if to == Some(IssueState::Open) && issue.pull.is_some() {
        match hubdouble_api_pulls::reopen(tx, git, actor, issue) {
            Ok(()) => {}
            Err(refused) if refused.status == 422 => {
                to = None;
                refusal = Some(refused);
            }
            Err(other) => return Err(other),
        }
    }
    if let Some(t) = title.filter(|t| *t != issue.title && refusal.is_none()) {
        let from = std::mem::replace(&mut issue.title, t);
        changes.insert("title".to_owned(), Value::from(from));
    }
    Ok((changes, to, refusal))
}

#[derive(Default)]
struct Sorted {
    labels: (Vec<i64>, Vec<i64>),
    assignees: (Vec<i64>, Vec<i64>),
    moved: Option<Moved>,
}

fn sort_out(
    tx: &mut TxMut<'_>,
    repo: &Repo,
    who: &Who,
    issue: &mut Issue,
    (names, logins, milestone): (Option<Vec<String>>, Option<Vec<String>>, Option<Value>),
    refused: bool,
) -> Result<Sorted, ApiError> {
    let mut out = Sorted::default();
    if let Some(names) = names {
        let ids: Vec<i64> = crate::labels::ensure(tx, repo, who.account.id, &names)?
            .iter()
            .map(|l| l.id)
            .collect();
        out.labels = diff(&issue.label_ids, &ids);
        issue.label_ids = ids;
    }
    if let Some(logins) = logins {
        let ids = assignee_ids(tx, repo, Some(issue), &logins)?;
        out.assignees = diff(&issue.assignee_ids, &ids);
        issue.assignee_ids = ids;
    }
    if let Some(value) = milestone {
        match milestones::named(tx, repo, &value) {
            Ok(to) => out.moved = moved(tx, issue.id, to),
            Err(_) if refused => {}
            Err(unknown) => return Err(unknown),
        }
    }
    Ok(out)
}

pub(crate) fn update(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Edit {
        title,
        body,
        state,
        reason,
        labels: names,
        assignees: logins,
        milestone,
    } = Edit::parse(&ctx.body()?)?;
    let repo = ctx.repo()?.clone();
    let number = ctx.param_i64("issue_number")?;
    let who = who(ctx, &repo)?;
    let (urls, actor) = (ctx.urls().clone(), ctx.actor().clone());
    let now = ctx.now();
    let (tx, git) = ctx.tx_mut_and_git()?;
    let old = issue_by_number(tx, &repo, number)?;
    if !who.can(RepoRole::Triage) && old.user_id != who.account.id {
        return Err(ApiError::forbidden("Must have admin rights to Repository."));
    }
    let mut issue = Issue::clone(&old);
    let (changes, reopened_or_closed, refusal) =
        in_order(tx, (git, &actor), &mut issue, (title, body), state)?;
    if !changes.is_empty() {
        issue.last_edited_at = Some(now);
    }
    apply_state(&mut issue, reopened_or_closed, reason, who.account.id, now);
    let Sorted {
        labels: (added_labels, removed_labels),
        assignees: (added_assignees, removed_assignees),
        moved,
    } = if who.can(RepoRole::Write) {
        sort_out(
            tx,
            &repo,
            &who,
            &mut issue,
            (names, logins, milestone),
            refusal.is_some(),
        )?
    } else {
        Sorted::default()
    };
    if issue == *old && moved.is_none() {
        return match refusal {
            Some(refused) => hubdouble_api_pulls::kept(&refused),
            None => view_reply(tx, &urls, &repo, &old),
        };
    }
    issue.updated_at = now;
    let issue = Arc::new(issue);
    tx.table_mut::<Issues>().replace(issue.clone())?;
    if reopened_or_closed == Some(IssueState::Closed) && issue.pull.is_some() {
        hubdouble_api_pulls::sync_refs(tx, git, &issue)?;
    }
    let sender = who.account.id;
    if let Some(from) = changes.get("title").and_then(Value::as_str) {
        let what = What::Renamed {
            from: from.to_owned(),
            to: issue.title.clone(),
        };
        events::record(tx, &issue, sender, who.via_app, what, now)?;
    }
    let mut change = Change::new(&repo, &who, git, now);
    if !changes.is_empty() {
        let mut wrapped = Map::new();
        for (k, v) in changes {
            wrapped.extend(changed_from(&k, v));
        }
        let extra = vec![("changes", Value::Object(wrapped))];
        change.emit(tx, &issue, "edited", extra)?;
    }
    if issue.body != old.body {
        hubdouble_api_pulls::record_mentions(
            tx,
            &issue,
            sender,
            (old.body.as_deref(), issue.body.as_deref()),
            now,
        )?;
    }
    let issue = match reopened_or_closed {
        Some(to) => {
            change.state(tx, &issue, to)?;
            tx.table::<Issues>().get(issue.id).cloned().unwrap_or(issue)
        }
        None => issue,
    };
    change.labels(tx, &issue, &added_labels, true)?;
    change.labels(tx, &issue, &removed_labels, false)?;
    change.assignees(tx, &issue, &added_assignees, true)?;
    change.assignees(tx, &issue, &removed_assignees, false)?;
    change.milestones(tx, &issue, moved.as_ref())?;
    match refusal {
        Some(refused) => hubdouble_api_pulls::kept(&refused),
        None => view_reply(tx, &urls, &repo, &issue),
    }
}

pub(crate) fn add_labels(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let input: Value = ctx.body()?;
    let names = match input {
        Value::Array(_) => label_names(input)?,
        Value::Object(mut o) => match o.remove("labels") {
            Some(Value::Array(a)) if a.is_empty() => {
                return Err(invalid("Issue", "labels", "invalid"));
            }
            Some(v) => label_names(v)?,
            None => return Err(invalid("Issue", "labels", "missing_field")),
        },
        _ => return Err(invalid("Issue", "labels", "invalid")),
    };
    let repo = ctx.repo()?.clone();
    let number = ctx.param_i64("issue_number")?;
    let who = who(ctx, &repo)?;
    if !who.can(RepoRole::Triage) {
        return Err(ApiError::forbidden("Must have triage access to repository"));
    }
    let urls = ctx.urls().clone();
    let now = ctx.now();
    let (tx, git) = ctx.tx_mut_and_git()?;
    let old = issue_by_number(tx, &repo, number)?;
    let labels = crate::labels::applied(tx, &repo, &who, &names)?;
    let added: Vec<i64> = labels
        .iter()
        .map(|l| l.id)
        .filter(|id| !old.label_ids.contains(id))
        .collect();
    let issue = if added.is_empty() {
        old
    } else {
        let mut issue = Issue::clone(&old);
        issue.label_ids.extend(&added);
        issue.updated_at = now;
        let issue = Arc::new(issue);
        tx.table_mut::<Issues>().replace(issue.clone())?;
        Change::new(&repo, &who, git, now).labels(tx, &issue, &added, true)?;
        issue
    };
    let full = full_name(tx, &repo);
    Reply::json(&labels_of(tx, &urls, &full, &issue.label_ids))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_list_takes_names_and_name_objects() {
        let names = label_names(serde_json::json!(["bug", {"name": "agent"}])).unwrap();
        assert_eq!(names, ["bug", "agent"]);
        assert!(label_names(serde_json::json!([1])).is_err());
    }
}
