use std::sync::Arc;

use http::StatusCode;
use hubdouble_auth::{Actor, repo_role};
use hubdouble_git::Git;
use hubdouble_model::{
    Account, ApiError, Event, FieldError, Grant, Issue, IssueComment, Label, ReactionSubjectKind,
    Repo, RepoRole, Requirement, Scope,
};
use hubdouble_render::{self as r, ReactionRollup, Urls};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Apps, IssueComments, Labels, Reactions, Tx, TxMut};
use serde::Serialize;
use serde_json::{Map, Value};

pub(crate) const READ: Requirement = Requirement {
    any_of: &[Grant::read("issues"), Grant::read("pull_requests")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

pub(crate) const WRITE: Requirement = Requirement {
    any_of: &[Grant::write("issues"), Grant::write("pull_requests")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

pub(crate) const ISSUES_READ: Requirement = Requirement {
    any_of: &[Grant::read("issues")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

pub(crate) const ISSUES_WRITE: Requirement = Requirement {
    any_of: &[Grant::write("issues")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

pub(crate) const DEFAULT_LABEL_COLOR: &str = "ededed";

pub(crate) fn invalid(resource: &str, field: &str, code: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: resource.to_owned(),
        field: field.to_owned(),
        code: code.to_owned(),
        message: None,
        value: None,
    })
}

pub(crate) fn invalid_value(resource: &str, field: &str, value: &str) -> ApiError {
    let mut e = invalid(resource, field, "invalid");
    if let Some(error) = e.errors.first_mut() {
        error.value = Some(value.into());
    }
    e
}

pub(crate) fn created(body: &impl Serialize, location: &str) -> Result<Reply, ApiError> {
    Reply::json(body)?
        .status(StatusCode::CREATED)
        .header(http::header::LOCATION, location)
}

pub(crate) fn label_filter(labels: Option<&str>) -> impl Iterator<Item = &str> {
    labels
        .map(|l| l.trim_end_matches(','))
        .filter(|l| !l.is_empty())
        .into_iter()
        .flat_map(|l| l.split(','))
}

pub(crate) fn page_or_empty<T, R: Serialize>(
    ctx: &Ctx<'_>,
    items: &[T],
    render: impl FnMut(&T) -> R,
) -> Result<Reply, ApiError> {
    if items.is_empty() {
        ctx.page_params()?;
        return Reply::json(&Vec::<Value>::new());
    }
    ctx.page(items, render)
}

/// The JSON form of a rendered value where no error can be returned; a value that serde cannot
/// write becomes `null` instead of the panic that `json!` would hide.
pub(crate) fn json_of(v: &impl Serialize) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

pub(crate) fn to_value(v: &impl Serialize) -> Result<Value, ApiError> {
    serde_json::to_value(v).map_err(|e| ApiError::internal(e.to_string()))
}

pub(crate) fn full_name(tx: &Tx, repo: &Repo) -> String {
    let owner = tx
        .table::<Accounts>()
        .get(repo.owner_id)
        .map_or("", |a| a.login.as_str());
    format!("{owner}/{}", repo.name)
}

pub(crate) fn user(tx: &Tx, urls: &Urls, id: i64) -> Option<r::SimpleUser> {
    tx.table::<Accounts>()
        .get(id)
        .map(|a| r::SimpleUser::new(urls, a))
}

pub(crate) fn author(tx: &Tx, urls: &Urls, id: i64) -> r::SimpleUser {
    r::SimpleUser::new(urls, tx.table::<Accounts>().author(id))
}

pub(crate) use hubdouble_api_pulls::association;

pub(crate) fn integration(tx: &Tx, urls: &Urls, app_id: Option<i64>) -> Option<r::Integration> {
    let app = tx.table::<Apps>().get(app_id?)?;
    let owner = tx.table::<Accounts>().get(app.owner_id)?;
    Some(r::Integration::new(urls, app, owner))
}

pub(crate) fn label_view(urls: &Urls, full: &str, l: &Label) -> r::Label {
    r::Label::new(urls, l, full)
}

/// The labels of `ids` in GitHub's order, oldest label first.
pub(crate) fn labels_of(tx: &Tx, urls: &Urls, full: &str, ids: &[i64]) -> Vec<r::Label> {
    let labels = tx.table::<Labels>();
    let mut rows: Vec<_> = ids.iter().filter_map(|id| labels.get(*id)).collect();
    rows.sort_unstable_by_key(|l| l.id);
    rows.into_iter()
        .map(|l| label_view(urls, full, l))
        .collect()
}

fn rollup(tx: &Tx, url: String, kind: ReactionSubjectKind, subject: i64) -> ReactionRollup {
    ReactionRollup::new(
        url,
        tx.table::<Reactions>()
            .children(subject)
            .filter(|r| r.subject_kind == kind)
            .map(AsRef::as_ref),
    )
}

/// The REST and webhook form of an issue of `repo`, whose full name is `full`.
#[must_use]
pub fn issue_view(tx: &Tx, urls: &Urls, repo: &Repo, full: &str, i: &Issue) -> r::Issue {
    let mut assignees: Vec<r::SimpleUser> = i
        .assignee_ids
        .iter()
        .filter_map(|id| user(tx, urls, *id))
        .collect();
    let first_assigned = assignees.first().cloned();
    assignees.sort_unstable_by_key(|u| u.id);
    let mut v = r::Issue::new(
        urls,
        i,
        full,
        Some(author(tx, urls, i.user_id)),
        labels_of(tx, urls, full, &i.label_ids),
        assignees,
    );
    v.assignee = first_assigned;
    v.milestone = crate::milestones::value_of(tx, urls, full, i.id);
    v.comments = count(tx.table::<IssueComments>().children(i.id).count());
    v.closed_by = i.closed_by.map(|id| author(tx, urls, id));
    v.author_association = association(tx, repo, i.user_id);
    v.performed_via_github_app = integration(
        tx,
        urls,
        tx.table::<Accounts>().get(i.user_id).and_then(|a| a.app_id),
    );
    v.reactions = rollup(
        tx,
        std::mem::take(&mut v.reactions.url),
        ReactionSubjectKind::Issue,
        i.id,
    );
    if i.pull.is_none() {
        v.sub_issues_summary = Some(crate::sub_issues::summary(tx, i.id));
        v.issue_dependencies_summary = Some(crate::dependencies::summary(tx, i.id));
        v.parent_issue_url = crate::sub_issues::parent_url(tx, urls, i.id);
    }
    if v.pinned_comment.is_some()
        && let Some(c) = crate::pins::pinned_on(tx, i.id)
    {
        v.pinned_comment = Some(json_of(&comment_view(tx, urls, repo, full, i, &c)));
    }
    v
}

/// The REST and webhook form of a comment on `issue`.
#[must_use]
pub fn comment_view(
    tx: &Tx,
    urls: &Urls,
    repo: &Repo,
    full: &str,
    issue: &Issue,
    c: &IssueComment,
) -> r::IssueComment {
    let mut v = r::IssueComment::new(
        urls,
        c,
        full,
        issue.number,
        issue.pull.is_some(),
        Some(author(tx, urls, c.user_id)),
    );
    v.author_association = association(tx, repo, c.user_id);
    v.performed_via_github_app = integration(tx, urls, c.via_app_id);
    v.reactions = rollup(
        tx,
        std::mem::take(&mut v.reactions.url),
        ReactionSubjectKind::IssueComment,
        c.id,
    );
    if v.pin.is_some() {
        v.pin = Some(crate::pins::pin_of(tx, urls, c.id));
    }
    v
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

pub(crate) struct Who {
    pub(crate) account: Arc<Account>,
    pub(crate) via_app: Option<i64>,
    pub(crate) role: RepoRole,
}

impl Who {
    pub(crate) fn can(&self, role: RepoRole) -> bool {
        self.role >= role
    }
}

pub(crate) fn who(ctx: &Ctx<'_>, repo: &Repo) -> Result<Who, ApiError> {
    match ctx.actor() {
        Actor::Installation { app, bot, .. } => Ok(Who {
            account: bot.clone(),
            via_app: Some(app.id),
            role: RepoRole::Admin,
        }),
        Actor::User { user, .. } => Ok(Who {
            role: repo_role(ctx.tx(), user.id, repo).unwrap_or(RepoRole::Read),
            account: user.clone(),
            via_app: None,
        }),
        Actor::Anonymous | Actor::App { .. } => Err(ApiError::forbidden(
            "Resource not accessible by integration",
        )),
    }
}

pub(crate) fn payload_urls(tx: &Tx) -> Urls {
    Urls::new(tx.config(), "")
}

pub(crate) fn emit(
    tx: &mut TxMut<'_>,
    name: &'static str,
    action: &'static str,
    repo: &Repo,
    sender: i64,
    payload: Map<String, Value>,
) {
    hubdouble_hooks::emit(
        tx,
        Event {
            name,
            action: Some(action),
            repo_id: Some(repo.id),
            org_id: None,
            sender_id: sender,
            app_id: None,
            installation_id: None,
            payload,
        },
    );
}

pub(crate) struct Subject {
    pull_number: Option<i64>,
    value: Value,
}

pub(crate) fn subject(tx: &Tx, git: &Git, repo: &Repo, issue: &Issue) -> Result<Subject, ApiError> {
    let urls = payload_urls(tx);
    let value = if issue.pull.is_some() {
        let mut pull = to_value(&hubdouble_api_pulls::pull_request(git, tx, &urls, issue)?)?;
        if let Some(milestone) =
            crate::milestones::value_of(tx, &urls, &full_name(tx, repo), issue.id)
            && let Some(members) = pull.as_object_mut()
        {
            members.insert("milestone".to_owned(), milestone);
        }
        pull
    } else {
        to_value(&issue_view(tx, &urls, repo, &full_name(tx, repo), issue))?
    };
    Ok(Subject {
        pull_number: issue.pull.is_some().then_some(issue.number),
        value,
    })
}

pub(crate) fn emit_subject(
    tx: &mut TxMut<'_>,
    repo: &Repo,
    subject: &Subject,
    action: &'static str,
    sender: i64,
    extra: Vec<(&'static str, Value)>,
) {
    let mut p = Map::new();
    let name = if let Some(number) = subject.pull_number {
        p.insert("number".to_owned(), Value::from(number));
        p.insert("pull_request".to_owned(), subject.value.clone());
        "pull_request"
    } else {
        p.insert("issue".to_owned(), subject.value.clone());
        "issues"
    };
    for (k, v) in extra {
        p.insert(k.to_owned(), v);
    }
    emit(tx, name, action, repo, sender, p);
}

pub(crate) fn emit_issue(
    tx: &mut TxMut<'_>,
    git: &Git,
    repo: &Repo,
    issue: &Issue,
    action: &'static str,
    sender: i64,
    extra: Vec<(&'static str, Value)>,
) -> Result<(), ApiError> {
    let subject = subject(tx, git, repo, issue)?;
    emit_subject(tx, repo, &subject, action, sender, extra);
    Ok(())
}

pub(crate) fn changed_from(field: &str, old: Value) -> Map<String, Value> {
    let mut from = Map::new();
    from.insert("from".to_owned(), old);
    let mut changes = Map::new();
    changes.insert(field.to_owned(), Value::Object(from));
    changes
}
