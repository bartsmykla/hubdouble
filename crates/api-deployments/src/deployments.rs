use std::collections::BTreeMap;
use std::sync::Arc;

use http::StatusCode;
use http::header::LOCATION;
use hubdouble_admin::ruleset_repository;
use hubdouble_auth::{Actor, Target, authorize};
use hubdouble_git::{EntryMode, Git, GitError, ObjectData, ObjectId, TreeEntry};
use hubdouble_hooks::emit;
use hubdouble_model::{
    ApiError, Conclusion, Environment, Event, FieldError, Grant, Repo, Requirement, RunStatus,
    Scope, StatusState, Timestamp, TokenKind, node_id,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{CheckRuns, Environments, Repos, Rulesets, Statuses, Tx, TxMut};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

use crate::rows::{DEPLOYMENT, Deployment, DeploymentStatuses, Deployments, State, latest};
use crate::view::{View, webhook_form};

const CREATE_DOCS: &str =
    "https://docs.github.com/rest/deployments/deployments#create-a-deployment";
const MAX_ENVIRONMENT_NAME: usize = 255;
const WRITE_WORKFLOWS: Requirement = Requirement {
    any_of: &[Grant::write("workflows")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &["workflow"],
};
#[derive(Debug, Clone, Copy)]
pub(crate) struct Author {
    pub(crate) account: i64,
    pub(crate) app: Option<i64>,
}

pub(crate) fn author(ctx: &Ctx<'_>) -> Result<Author, ApiError> {
    match ctx.actor() {
        Actor::Installation { bot, .. } => Ok(Author {
            account: bot.id,
            app: None,
        }),
        Actor::User { user, .. } => Ok(Author {
            account: user.id,
            app: None,
        }),
        Actor::Anonymous | Actor::App { .. } => Err(ApiError::unauthorized()),
    }
}

pub(crate) fn same_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn valid_environment(name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= MAX_ENVIRONMENT_NAME
}
pub(crate) fn ensure_environment(
    tx: &mut TxMut<'_>,
    repo_id: i64,
    name: &str,
    now: Timestamp,
) -> Result<Arc<Environment>, ApiError> {
    if let Some(found) = tx.table::<Environments>().by_name(repo_id, name) {
        return Ok(found.clone());
    }
    if !valid_environment(name) {
        return Err(ApiError::unprocessable("Invalid environment name"));
    }
    let id = tx.next_id();
    Ok(tx.table_mut::<Environments>().insert(Environment {
        id,
        node_id: node_id::entity(node_id::ENVIRONMENT, id),
        repo_id,
        name: name.to_owned(),
        created_at: now,
        updated_at: now,
    })?)
}

pub(crate) struct NewDeployment {
    pub(crate) repo_id: i64,
    pub(crate) sha: String,
    pub(crate) reference: String,
    pub(crate) task: Option<String>,
    pub(crate) payload: Value,
    pub(crate) environment: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) transient_environment: Option<bool>,
    pub(crate) production_environment: Option<bool>,
}

pub(crate) fn stored_payload(payload: Option<Value>) -> Result<Value, ApiError> {
    match payload {
        None => Ok(json!({})),
        Some(Value::String(text)) => Ok(match serde_json::from_str::<Value>(&text) {
            Ok(parsed @ Value::Object(_)) => parsed,
            _ if text.is_empty() => json!({}),
            _ => Value::String(text),
        }),
        Some(object @ Value::Object(_)) => Ok(object),
        Some(_) => Err(ApiError::unprocessable(
            "Invalid request.\n\nFor 'properties/payload', the value is neither an object nor a string.",
        )),
    }
}

fn governed(tx: &Tx, repo: &Repo, branch: &str) -> bool {
    let repos = tx.table::<Repos>();
    let root = repos.get(repos.root(repo.id)).map_or(repo, |r| &**r);
    let target = ruleset_repository(tx, repo);
    let root_target = ruleset_repository(tx, root);
    tx.table::<Rulesets>()
        .iter()
        .any(|r| r.applies_to_branch(target, branch) || r.applies_to_push(target, root_target))
}
pub(crate) fn insert(
    tx: &mut TxMut<'_>,
    author: Author,
    new: NewDeployment,
    id: Option<i64>,
    now: Timestamp,
) -> Result<Arc<Deployment>, ApiError> {
    let environment = new
        .environment
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| "production".to_owned());
    ensure_environment(tx, new.repo_id, &environment, now)?;
    let id = id.unwrap_or_else(|| tx.next_id());
    let deployment = tx.table_mut::<Deployments>().insert(Deployment {
        id,
        node_id: node_id::entity(DEPLOYMENT, id),
        repo_id: new.repo_id,
        sha: new.sha,
        reference: new.reference,
        task: new.task.unwrap_or_else(|| "deploy".to_owned()),
        payload: new.payload,
        production_environment: new
            .production_environment
            .unwrap_or(environment == "production"),
        original_environment: environment.clone(),
        environment,
        description: new.description,
        creator_id: author.account,
        app_id: author.app,
        transient_environment: new.transient_environment.unwrap_or(false),
        created_at: now,
        updated_at: now,
    })?;
    let urls = Urls::new(tx.config(), "");
    let rendered = webhook_form(&View::of(tx, &urls, deployment.repo_id)?.deployment(&deployment))?;
    emit(
        tx,
        Event {
            name: "deployment",
            action: Some("created"),
            repo_id: Some(deployment.repo_id),
            org_id: None,
            sender_id: author.account,
            app_id: None,
            installation_id: None,
            payload: Map::from_iter([
                ("deployment".to_owned(), rendered),
                ("workflow".to_owned(), Value::Null),
                ("workflow_run".to_owned(), Value::Null),
            ]),
        },
    );
    Ok(deployment)
}

pub(crate) fn commit(tx: &Tx, git: &Git, repo: i64, reference: &str) -> Option<ObjectId> {
    let object = git.expression(tx, repo, reference).ok()?;
    git.peel_to_commit(tx, repo, object.id).ok()
}

pub(crate) fn no_ref(reference: &str) -> ApiError {
    ApiError::unprocessable(format!("No ref found for: {reference}"))
}
fn branch(tx: &Tx, git: &Git, repo: &Repo, reference: &str, head: ObjectId) -> Option<String> {
    let full = if reference.starts_with("refs/") {
        reference.to_owned()
    } else {
        ["refs/", "refs/tags/", "refs/heads/"]
            .iter()
            .map(|prefix| format!("{prefix}{reference}"))
            .find(|name| git.resolve_ref(tx, repo.id, name).is_ok())?
    };
    let tip = git.resolve_ref(tx, repo.id, &full).ok()?;
    (full.starts_with("refs/heads/") && tip == head).then_some(full)
}

pub(crate) fn object_body(ctx: &Ctx<'_>) -> Result<(), ApiError> {
    let body = ctx.raw_body();
    let object = matches!(
        body.iter().find(|b| !b.is_ascii_whitespace()),
        None | Some(b'{' | b'n')
    );
    if object || serde_json::from_slice::<Value>(body).is_err() {
        return Ok(());
    }
    Err(ApiError::unprocessable(
        "Invalid request.\n\nThe request body is not an object.",
    ))
}

const WORKFLOWS: &str = ".github/workflows";

struct Trees<'a> {
    tx: &'a Tx,
    git: &'a Git,
    repo: i64,
}

impl Trees<'_> {
    fn workflows(&self, commit: ObjectId) -> Result<Option<ObjectId>, ApiError> {
        match self
            .git
            .expression(self.tx, self.repo, &format!("{commit}:{WORKFLOWS}"))
        {
            Ok(object) if matches!(object.data, ObjectData::Tree(_)) => Ok(Some(object.id)),
            Ok(_) | Err(GitError::NotFound | GitError::WrongKind) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn entries(&self, id: Option<ObjectId>) -> Result<Arc<[TreeEntry]>, ApiError> {
        let Some(id) = id else {
            return Ok(Arc::from([]));
        };
        match self.git.object(self.tx, self.repo, id)?.data {
            ObjectData::Tree(entries) => Ok(entries),
            _ => Err(GitError::WrongKind.into()),
        }
    }

    fn changed_path(
        &self,
        (before, after): (Option<ObjectId>, Option<ObjectId>),
        held: &[ObjectId],
    ) -> Result<Option<String>, ApiError> {
        let mut changed = Vec::new();
        self.changes(before, after, WORKFLOWS, &mut changed)?;
        for (path, new) in changed {
            if let Some(new) = new
                && self.held_elsewhere(held, &path, new)?
            {
                continue;
            }
            return Ok(Some(path));
        }
        Ok(None)
    }

    fn held_elsewhere(
        &self,
        tips: &[ObjectId],
        path: &str,
        blob: ObjectId,
    ) -> Result<bool, ApiError> {
        for tip in tips {
            match self
                .git
                .expression(self.tx, self.repo, &format!("{tip}:{path}"))
            {
                Ok(object) if object.id == blob => return Ok(true),
                Ok(_) | Err(GitError::NotFound | GitError::WrongKind) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }

    fn changes(
        &self,
        before: Option<ObjectId>,
        after: Option<ObjectId>,
        prefix: &str,
        out: &mut Vec<(String, Option<ObjectId>)>,
    ) -> Result<(), ApiError> {
        if before == after {
            return Ok(());
        }
        let before = self.entries(before)?;
        let after = self.entries(after)?;
        let prior = before.iter().map(|entry| {
            (
                Some(entry),
                after.iter().find(|next| next.name == entry.name),
            )
        });
        let added = after
            .iter()
            .filter(|next| before.iter().all(|entry| entry.name != next.name))
            .map(|entry| (None, Some(entry)));
        for (old, new) in prior.chain(added) {
            if old == new {
                continue;
            }
            let Some(name) = old.or(new).map(|e| &e.name) else {
                continue;
            };
            let path = format!("{prefix}/{name}");
            let tree =
                |e: Option<&TreeEntry>| e.filter(|e| e.mode == EntryMode::Tree).map(|e| e.id);
            let file = new.filter(|e| e.mode != EntryMode::Tree);
            if old.is_some_and(|e| e.mode != EntryMode::Tree) || file.is_some() {
                out.push((path.clone(), file.map(|e| e.id)));
            }
            if tree(old).is_some() || tree(new).is_some() {
                self.changes(tree(old), tree(new), &path, out)?;
            }
        }
        Ok(())
    }
}

fn workflow_refusal(actor: &Actor, path: &str) -> ApiError {
    let (who, right) = match actor {
        Actor::User { token, .. } if token.kind == TokenKind::Personal => {
            ("a Personal Access Token", "`workflow` scope")
        }
        Actor::User { token, .. } if token.app_id.is_none() => ("an OAuth App", "`workflow` scope"),
        _ => ("a GitHub App", "`workflows` permission"),
    };
    ApiError::forbidden(format!(
        "refusing to allow {who} to create or update workflow `{path}` without {right}"
    ))
}

fn writes_workflows(tx: &Tx, actor: &Actor, repo: &Arc<Repo>) -> Result<bool, ApiError> {
    if let Actor::User { token, .. } = actor
        && !acts_for_an_app(actor)
    {
        return Ok(token.scopes.iter().any(|scope| scope == "workflow"));
    }
    match authorize(tx, actor, &WRITE_WORKFLOWS, Target::Repo(repo)) {
        Ok(()) => Ok(true),
        Err(error) if error.status == 403 => Ok(false),
        Err(error) => Err(error),
    }
}

fn acts_for_an_app(actor: &Actor) -> bool {
    match actor {
        Actor::Installation { .. } => true,
        Actor::User { token, .. } => token.kind != TokenKind::Personal && token.app_id.is_some(),
        Actor::Anonymous | Actor::App { .. } => false,
    }
}

struct Merge<'a> {
    repo: &'a Arc<Repo>,
    actor: &'a Actor,
    sender: i64,
    reference: &'a str,
    head: ObjectId,
}

fn auto_merge(tx: &mut TxMut<'_>, git: &Git, merge: &Merge<'_>) -> Result<Option<Reply>, ApiError> {
    let Merge {
        repo,
        actor,
        sender,
        reference,
        head,
    } = *merge;
    let default = &repo.default_branch;
    let source = format!("refs/heads/{default}");
    let Ok(tip) = git.resolve_ref(tx, repo.id, &source) else {
        return Ok(None);
    };
    if git.is_ancestor(tx, repo.id, tip, head)? {
        return Ok(None);
    }
    let conflict =
        |into: &str| ApiError::conflict(format!("Conflict merging {default} into {into}"));
    let Some(full) = branch(tx, git, repo, reference, head) else {
        return if git.mergeable(tx, repo.id, head, tip)? {
            Ok(None)
        } else {
            Err(conflict(reference))
        };
    };
    let name = full.strip_prefix("refs/heads/").unwrap_or(&full);
    if governed(tx, repo, name) {
        return Err(conflict(name));
    }
    let message = format!("Auto-merged {default} into {name} on deployment.");
    let merged = match git.merge(tx, repo.id, sender, &full, &source, &message) {
        Ok(merged) => merged.commit,
        Err(GitError::Conflict { .. }) => return Err(conflict(name)),
        Err(other) => return Err(other.into()),
    };
    let trees = Trees {
        tx,
        git,
        repo: repo.id,
    };
    let change = (trees.workflows(head)?, trees.workflows(merged)?);
    let held: Vec<ObjectId> = if acts_for_an_app(actor) {
        Vec::new()
    } else {
        git.refs(tx, repo.id, "refs/heads/")
            .into_iter()
            .filter(|branch| branch.name != full)
            .map(|branch| branch.target)
            .collect()
    };
    if let Some(path) = trees.changed_path(change, &held)?
        && !writes_workflows(tx, actor, repo)?
    {
        return Err(workflow_refusal(actor, &path));
    }
    Ok(Some(
        Reply::json(&json!({ "message": message }))?.status(StatusCode::ACCEPTED),
    ))
}

fn check_state(status: RunStatus, conclusion: Option<Conclusion>) -> &'static str {
    match conclusion {
        Some(conclusion) if status == RunStatus::Completed => conclusion.as_str(),
        _ => status.as_str(),
    }
}

fn same_context(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

type Newest = BTreeMap<String, (i64, String, &'static str)>;

fn record(newest: &mut Newest, id: i64, name: &str, state: &'static str) {
    let key = name.to_lowercase();
    let first = newest.get(&key).map_or(id, |(first, _, _)| *first);
    newest.insert(key, (first, name.to_owned(), state));
}

fn contexts(tx: &Tx, repo: i64, sha: &str) -> Vec<(String, &'static str)> {
    let passed = StatusState::Success.as_str();
    let (mut checks, mut statuses) = (Newest::new(), Newest::new());
    for run in tx
        .table::<CheckRuns>()
        .in_repo(repo)
        .filter(|r| r.head_sha == sha)
    {
        let state = check_state(run.status, run.conclusion);
        record(&mut checks, run.id, &run.name, state);
    }
    for status in tx
        .table::<Statuses>()
        .in_repo(repo)
        .filter(|s| s.sha == sha)
    {
        record(
            &mut statuses,
            status.id,
            &status.context,
            status.state.as_str(),
        );
    }
    for (key, (first, name, state)) in statuses {
        match checks.get_mut(&key) {
            Some(check) if check.2 != passed => check.0 = check.0.min(first),
            Some(check) => *check = (check.0.min(first), name, state),
            None => {
                checks.insert(key, (first, name, state));
            }
        }
    }
    let mut ordered: Vec<_> = checks.into_values().collect();
    ordered.sort_unstable_by_key(|(first, _, _)| *first);
    ordered
        .into_iter()
        .map(|(_, name, state)| (name, state))
        .collect()
}

struct Checked {
    passed: bool,
    contexts: Vec<(String, &'static str)>,
}

fn checked(known: Vec<(String, &'static str)>, required: Option<&[String]>) -> Checked {
    let passed = StatusState::Success.as_str();
    let (contexts, complete) = match required {
        None => (known, true),
        Some(required) => {
            let complete = required
                .iter()
                .all(|name| known.iter().any(|(context, _)| same_context(context, name)));
            let wanted = known
                .into_iter()
                .filter(|(context, _)| required.iter().any(|name| same_context(context, name)))
                .collect();
            (wanted, complete)
        }
    };
    Checked {
        passed: complete && contexts.iter().all(|(_, state)| *state == passed),
        contexts,
    }
}

fn checks_failed(reference: &str, listed: &[(String, &'static str)]) -> Result<Reply, ApiError> {
    let contexts: Vec<Value> = listed
        .iter()
        .map(|(context, state)| json!({"context": context, "state": state}))
        .collect();
    let body = json!({
        "message": format!("Conflict: Commit status checks failed for {reference}."),
        "errors": [{
            "contexts": contexts,
            "resource": "Deployment",
            "field": "required_contexts",
            "code": "invalid",
        }],
        "documentation_url": CREATE_DOCS,
        "status": "409",
    });
    Ok(Reply::json(&body)?.status(StatusCode::CONFLICT))
}

#[derive(Deserialize)]
struct Body {
    #[serde(rename = "ref", default, deserialize_with = "present")]
    reference: Option<String>,
    #[serde(default, deserialize_with = "present")]
    task: Option<String>,
    #[serde(default, deserialize_with = "present")]
    auto_merge: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    required_contexts: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    payload: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    environment: Option<String>,
    description: Option<String>,
    #[serde(default, deserialize_with = "present")]
    transient_environment: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    production_environment: Option<bool>,
}

pub(crate) fn present<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

pub(crate) fn create(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let author = author(ctx)?;
    object_body(ctx)?;
    let body: Body = ctx.body()?;
    let reference = body
        .reference
        .filter(|r| !r.is_empty())
        .ok_or_else(|| ApiError::unprocessable("Invalid request.\n\n\"ref\" wasn't supplied."))?;
    let payload = stored_payload(body.payload)?;
    if body
        .environment
        .as_deref()
        .is_some_and(|name| !name.is_empty() && !valid_environment(name))
    {
        return Err(ApiError::unprocessable("Invalid environment name"));
    }
    let repo = ctx.repo()?.clone();
    let actor = ctx.actor().clone();
    let now = ctx.now();
    let (tx, git) = ctx.tx_mut_and_git()?;
    let head = commit(tx, git, repo.id, &reference).ok_or_else(|| no_ref(&reference))?;
    if body.auto_merge.unwrap_or(true) {
        let merge = Merge {
            repo: &repo,
            actor: &actor,
            sender: author.account,
            reference: &reference,
            head,
        };
        if let Some(merged) = auto_merge(tx, git, &merge)? {
            return Ok(merged);
        }
    }
    let sha = head.to_string();
    if body
        .required_contexts
        .as_ref()
        .is_none_or(|c| !c.is_empty())
    {
        let checked = checked(
            contexts(tx, repo.id, &sha),
            body.required_contexts.as_deref(),
        );
        if !checked.passed {
            return checks_failed(&reference, &checked.contexts);
        }
    }
    let new = NewDeployment {
        repo_id: repo.id,
        sha,
        reference,
        task: body.task,
        payload,
        environment: body.environment,
        description: body.description,
        transient_environment: body.transient_environment,
        production_environment: body.production_environment,
    };
    let deployment = insert(tx, author, new, None, now)?;
    let view = View::new(ctx.tx(), ctx.urls(), &repo)?;
    let rendered = view.deployment(&deployment);
    Reply::json(&rendered)?
        .status(StatusCode::CREATED)
        .header(LOCATION, &rendered.url)
}

pub(crate) fn found(ctx: &Ctx<'_>) -> Result<Arc<Deployment>, ApiError> {
    let repo = ctx.repo()?.id;
    ctx.tx()
        .table::<Deployments>()
        .get(ctx.param_i64("deployment_id")?)
        .filter(|d| d.repo_id == repo)
        .cloned()
        .ok_or_else(ApiError::not_found)
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let filter = |name: &str| ctx.query().get(name).filter(|v| !v.trim().is_empty());
    let (sha, reference, task, environment) = (
        filter("sha"),
        filter("ref"),
        filter("task"),
        filter("environment"),
    );
    let rows: Vec<&Arc<Deployment>> = ctx
        .tx()
        .table::<Deployments>()
        .in_repo(repo.id)
        .rev()
        .filter(|d| {
            sha.is_none_or(|v| v.trim_end().eq_ignore_ascii_case(&d.sha))
                && reference.is_none_or(|v| v == d.reference)
                && task.is_none_or(|v| same_name(v, &d.task))
                && environment.is_none_or(|v| same_name(v, &d.environment))
        })
        .collect();
    let view = View::new(ctx.tx(), ctx.urls(), repo)?;
    ctx.page(&rows, |d| view.deployment(d))
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let deployment = found(ctx)?;
    let view = View::new(ctx.tx(), ctx.urls(), ctx.repo()?)?;
    Reply::json(&view.deployment(&deployment))
}

pub(crate) fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let deployment = found(ctx)?;
    let tx = ctx.tx_mut()?;
    let statuses = tx.table::<DeploymentStatuses>();
    let active = latest(statuses, deployment.id).is_some_and(|s| s.state == State::Success);
    let alone = !tx
        .table::<Deployments>()
        .in_repo(deployment.repo_id)
        .any(|d| d.id != deployment.id && same_name(&d.environment, &deployment.environment));
    if active && !alone {
        return Err(
            ApiError::unprocessable("Validation Failed").with_error(FieldError {
                resource: String::new(),
                field: String::new(),
                code: String::new(),
                message: Some(
                    "We cannot delete an active deployment unless it is the only deployment in a given environment."
                        .to_owned(),
                ),
                value: None,
            }),
        );
    }
    let children: Vec<i64> = statuses.children(deployment.id).map(|s| s.id).collect();
    for id in children {
        tx.table_mut::<DeploymentStatuses>().remove(id);
    }
    tx.table_mut::<Deployments>().remove(deployment.id);
    Ok(Reply::empty())
}
