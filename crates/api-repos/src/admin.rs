use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use http::{Method, StatusCode};
use http_body_util::Full;
use hubdouble_admin::{
    AdminHandler, AdminRequest, Registrar, SeedCtx, Services, error_response, json_response,
    read_json,
};
use hubdouble_model::{ApiError, Environment, Release, Repo, node_id};
use hubdouble_render::{Repository, Urls};
use hubdouble_rest::Params;
use hubdouble_store::{Accounts, Deleted, Environments, Releases, Repos, Table, Tx, TxMut};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::edit::{Edit, Text};
use crate::settings::SettingsBody;

pub(crate) fn register(r: &mut Registrar<'_>) {
    let refresh_workflows = r
        .rest
        .entries()
        .any(|entry| entry.operation_id == "actions/get-workflow");
    r.admin.route(
        Method::PATCH,
        "/repos/{owner}/{repo}",
        route(move |tx, services, params, body| {
            edit_repo(tx, services, params, body, refresh_workflows)
        }),
    );
    r.store
        .register_table::<DeletedRepos>()
        .on_delete(remember_public_name);
    r.admin
        .route(Method::DELETE, "/repos/{owner}/{repo}", route(delete_repo));
    r.admin
        .route(Method::PATCH, "/releases/{release_id}", route(edit_release));
    r.admin.kind("environment", environment_kind);
    r.admin.route(
        Method::DELETE,
        "/environments/{owner}/{repo}/{name}",
        route(delete_environment),
    );
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvironmentSeed {
    #[serde(default)]
    id: Option<i64>,
    repository: String,
    name: String,
}

fn environment_kind(ctx: &mut SeedCtx<'_>, v: Value) -> Result<(), ApiError> {
    let s: EnvironmentSeed = decode(v)?;
    let repo = repo_by_full_name(&ctx.tx, &s.repository)?;
    if s.name.is_empty() {
        return Err(ApiError::unprocessable("name is empty"));
    }
    let id = s.id.unwrap_or_else(|| ctx.tx.next_id());
    let now = ctx.clock.now();
    ctx.tx.table_mut::<Environments>().insert(Environment {
        id,
        node_id: node_id::entity(node_id::ENVIRONMENT, id),
        repo_id: repo.id,
        name: s.name,
        created_at: now,
        updated_at: now,
    })?;
    Ok(())
}

fn delete_environment(
    tx: &mut TxMut<'_>,
    _: &Services,
    params: &Params,
    _: Value,
) -> Result<Option<Value>, ApiError> {
    let repo = named_repo(tx, params)?;
    let environment = tx
        .table::<Environments>()
        .by_name(repo.id, params.get("name").unwrap_or_default())
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    tx.delete(&Deleted::Environment(environment))?;
    Ok(None)
}

pub(crate) fn decode<T: DeserializeOwned>(v: Value) -> Result<T, ApiError> {
    serde_json::from_value(v).map_err(|e| ApiError::unprocessable(e.to_string()))
}

pub(crate) fn repo_by_full_name(tx: &Tx, full: &str) -> Result<Arc<Repo>, ApiError> {
    let unknown = || ApiError::unprocessable(format!("no repository {full}"));
    let (owner, name) = full.split_once('/').ok_or_else(unknown)?;
    let owner = tx.table::<Accounts>().by_login(owner).ok_or_else(unknown)?;
    tx.table::<Repos>()
        .by_name(owner.id, name)
        .cloned()
        .ok_or_else(unknown)
}

fn route(
    change: impl Fn(&mut TxMut<'_>, &Services, &Params, Value) -> Result<Option<Value>, ApiError>
    + Copy
    + Send
    + Sync
    + 'static,
) -> AdminHandler {
    Arc::new(move |req: AdminRequest| {
        Box::pin(async move {
            let AdminRequest {
                request,
                params,
                services,
            } = req;
            let body = match read_json(request, services.config.max_body_bytes).await {
                Ok(b) => b,
                Err(e) => return error_response(&e),
            };
            match services
                .store
                .update(|tx| change(tx, &services, &params, body))
            {
                Ok(Some(v)) => json_response(StatusCode::OK, &v),
                Ok(None) => {
                    let mut response = http::Response::new(Full::new(Bytes::new()));
                    *response.status_mut() = StatusCode::NO_CONTENT;
                    response
                }
                Err(e) => error_response(&e),
            }
        })
    })
}

fn named_repo(tx: &Tx, params: &Params) -> Result<Arc<Repo>, ApiError> {
    let owner = params.get("owner").unwrap_or_default();
    let name = params.get("repo").unwrap_or_default();
    tx.table::<Accounts>()
        .by_login(owner)
        .and_then(|o| tx.table::<Repos>().by_name(o.id, name))
        .cloned()
        .ok_or_else(ApiError::not_found)
}

fn sender(tx: &Tx, login: Option<&str>, default: i64) -> Result<i64, ApiError> {
    login.map_or(Ok(default), |l| {
        tx.table::<Accounts>()
            .by_login(l)
            .map(|a| a.id)
            .ok_or_else(|| ApiError::unprocessable(format!("no account {l}")))
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepoEdit {
    #[serde(default)]
    sender: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    homepage: Option<String>,
    #[serde(default)]
    default_branch: Option<String>,
    #[serde(default)]
    topics: Option<Vec<String>>,
    #[serde(default)]
    archived: Option<bool>,
    #[serde(default)]
    visibility: Option<String>,
    #[serde(default)]
    private: Option<bool>,
}

fn blank_to_none(v: String) -> Option<String> {
    (!v.is_empty()).then_some(v)
}

fn from(v: impl serde::Serialize) -> Value {
    json!({ "from": v })
}

fn rendered(tx: &Tx, repo: &Repo) -> Result<Value, ApiError> {
    let owner = crate::owner(tx, repo)?;
    serde_json::to_value(Repository::new(&Urls::new(tx.config(), ""), repo, owner))
        .map_err(|e| ApiError::internal(e.to_string()))
}

fn edit_repo(
    tx: &mut TxMut<'_>,
    services: &Services,
    params: &Params,
    body: Value,
    refresh_workflows: bool,
) -> Result<Option<Value>, ApiError> {
    let old = named_repo(tx, params)?;
    let e: RepoEdit = decode(body)?;
    let sender = sender(tx, e.sender.as_deref(), old.owner_id)?;
    let edit = Edit {
        name: e.name,
        owner: e.owner,
        description: e
            .description
            .map_or(Text::Keep, |d| Text::Set(blank_to_none(d))),
        homepage: e
            .homepage
            .map_or(Text::Keep, |h| Text::Set(blank_to_none(h))),
        default_branch: e.default_branch,
        topics: e.topics,
        archived: e.archived,
        visibility: crate::edit::named_visibility(e.visibility.as_deref())?,
        private: e.private,
        settings: SettingsBody::default(),
    };
    let new = crate::edit::change(
        tx,
        &services.git,
        services.clock.now(),
        &old,
        edit,
        sender,
        refresh_workflows,
    )?;
    Ok(Some(rendered(tx, &new)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SenderOnly {
    #[serde(default)]
    sender: Option<String>,
}

fn delete_repo(
    tx: &mut TxMut<'_>,
    _: &Services,
    params: &Params,
    body: Value,
) -> Result<Option<Value>, ApiError> {
    let repo = named_repo(tx, params)?;
    let s: SenderOnly = decode(body)?;
    let sender = sender(tx, s.sender.as_deref(), repo.owner_id)?;
    crate::emit(tx, "repository", "deleted", repo.id, sender, Map::new());
    tx.delete(&Deleted::Repo(repo))?;
    Ok(None)
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
fn remember_public_name(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    if let Deleted::Repo(repo) = deleted
        && !repo.is_private()
    {
        let owner = tx
            .table::<Accounts>()
            .get(repo.owner_id)
            .map_or_else(String::new, |a| a.login.clone());
        tx.table_mut::<DeletedRepos>()
            .get_mut()
            .0
            .insert(repo.id, format!("{owner}/{}", repo.name));
    }
    Ok(())
}

/// The last `owner/name` of deleted public repositories for issue event commit URLs.
#[derive(Clone, Default)]
pub struct DeletedRepos(HashMap<i64, String>);

impl Table for DeletedRepos {}

impl DeletedRepos {
    #[must_use]
    pub fn name(&self, repo_id: i64) -> Option<&str> {
        self.0.get(&repo_id).map(String::as_str)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseEdit {
    #[serde(default)]
    sender: Option<String>,
    #[serde(default)]
    tag_name: Option<String>,
    #[serde(default)]
    target_commitish: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: Option<bool>,
    #[serde(default)]
    prerelease: Option<bool>,
}

fn edit_release(
    tx: &mut TxMut<'_>,
    services: &Services,
    params: &Params,
    body: Value,
) -> Result<Option<Value>, ApiError> {
    let old = params
        .get("release_id")
        .and_then(|id| id.parse().ok())
        .and_then(|id| tx.table::<Releases>().get(id))
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    let e: ReleaseEdit = decode(body)?;
    crate::releases::check_body(e.body.as_deref())?;
    let repo = tx
        .table::<Repos>()
        .get(old.repo_id)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    let sender = sender(tx, e.sender.as_deref(), old.author_id)?;
    let now = services.clock.now();
    let mut new = Release::clone(&old);
    let mut changes = Map::new();
    if let Some(n) = e.name.filter(|n| Some(n) != old.name.as_ref()) {
        changes.insert(
            "name".to_owned(),
            from(old.name.clone().unwrap_or_default()),
        );
        new.name = Some(n);
    }
    if let Some(b) = e.body.filter(|b| Some(b) != old.body.as_ref()) {
        changes.insert(
            "body".to_owned(),
            from(old.body.clone().unwrap_or_default()),
        );
        new.body = Some(b);
    }
    if let Some(t) = e.tag_name {
        new.tag_name = t;
    }
    if let Some(t) = e.target_commitish {
        new.target_commitish = t;
    }
    if let Some(p) = e.prerelease {
        new.prerelease = p;
    }
    if let Some(d) = e.draft {
        new.draft = d;
    }
    let differs = new != *old;
    let published = old.draft && !new.draft;
    if published {
        new.published_at = Some(now);
    }
    if !new.draft {
        crate::releases::ensure_tag(
            tx,
            &services.git,
            &repo,
            sender,
            &new.tag_name,
            &new.target_commitish,
        )?;
    }
    let moved = new.tag_name != old.tag_name || new.target_commitish != old.target_commitish;
    if published || moved {
        let at = (new.tag_name.as_str(), new.target_commitish.as_str());
        new.created_at =
            crate::release_writes::commit_date(tx, &services.git, &repo, at, old.created_at);
    }
    new.updated_at = now;
    tx.table_mut::<Releases>().replace(new.clone())?;
    if published && !new.prerelease {
        crate::release_writes::clear_mark(tx, repo.id);
    }
    crate::release_writes::written(tx, repo.id, now);
    let action = if published {
        Some("published")
    } else if !new.draft && differs {
        Some("edited")
    } else {
        None
    };
    if let Some(action) = action {
        let mut p = crate::releases::payload(tx, &services.git, &new)?;
        if action == "edited" {
            p.insert("changes".to_owned(), Value::Object(changes));
        }
        crate::emit(tx, "release", action, repo.id, sender, p);
    }
    let urls = Urls::new(tx.config(), "");
    let out = crate::releases::render(tx, &urls, &new)?;
    Ok(Some(
        serde_json::to_value(out).map_err(|e| ApiError::internal(e.to_string()))?,
    ))
}
