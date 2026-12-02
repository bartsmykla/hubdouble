use std::sync::Arc;

use http::Method;
use hubdouble_admin::{AdminRequest, Registrar, SeedCtx, error_response, json_response};
use hubdouble_auth::Actor;
use hubdouble_model::{
    AccountKind, ApiError, Conclusion, Grant, Repo, RepositorySelection, Requirement, Timestamp,
};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Deleted, Entity, Environments, Repos, Rows, Table, Tx, TxMut};
use serde::{Deserialize, Serialize};

use crate::oidc;

const SECRETS: Requirement = Requirement {
    scopes: &["repo"],
    ..crate::repository(&[Grant::read("secrets")])
};
const VARIABLES: Requirement = Requirement {
    scopes: &["repo"],
    ..crate::repository(&[Grant::read("actions_variables")])
};

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Settings {
    #[default]
    None,
    Success,
    Failure,
}

impl Table for Settings {}

impl Settings {
    pub(crate) fn conclusion(self) -> Option<Conclusion> {
        match self {
            Self::None => None,
            Self::Success => Some(Conclusion::Success),
            Self::Failure => Some(Conclusion::Failure),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    auto_complete: Option<Settings>,
    oidc_signing_key: Option<String>,
}

pub(crate) type Entries = Rows<Entry>;

pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    let owner = match deleted {
        Deleted::Repo(repo) => Owner::Repo(repo.id),
        Deleted::Account(account) => Owner::Org(account.id),
        Deleted::Environment(environment) => Owner::Environment(environment.id),
        Deleted::Team(_) | Deleted::Installation(_) => return Ok(()),
    };
    tx.table_mut::<Entries>().remove_where(|e| e.owner == owner);
    let Owner::Repo(id) = owner else {
        return Ok(());
    };
    let selecting: Vec<_> = tx
        .table::<Entries>()
        .iter()
        .filter(|e| e.selected.contains(&id))
        .cloned()
        .collect();
    for entry in selecting {
        let mut entry = (*entry).clone();
        entry.selected.retain(|r| *r != id);
        tx.table_mut::<Entries>().replace(entry)?;
    }
    Ok(())
}

/// What an Actions secret or variable belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Owner {
    Repo(i64),
    Org(i64),
    Environment(i64),
}

impl Owner {
    pub(crate) fn id(self) -> i64 {
        match self {
            Self::Repo(id) | Self::Org(id) | Self::Environment(id) => id,
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::Repo(_) => "repo",
            Self::Org(_) => "org",
            Self::Environment(_) => "environment",
        }
    }

    /// The most entries of one kind that GitHub keeps for an owner.
    pub(crate) fn most(self) -> usize {
        match self {
            Self::Repo(_) => 500,
            Self::Org(_) => 1000,
            Self::Environment(_) => 100,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Entry {
    pub(crate) id: i64,
    pub(crate) owner: Owner,
    pub(crate) variable: bool,
    pub(crate) visibility: Option<Visibility>,
    pub(crate) selected: Vec<i64>,
    pub(crate) value: EntryValue,
}

impl Entity for Entry {
    fn id(&self) -> i64 {
        self.id
    }

    fn parent_id(&self) -> Option<i64> {
        Some(self.owner.id())
    }

    fn keys(&self) -> Vec<String> {
        vec![key(self.owner, self.variable, &self.value.name)]
    }
}

#[derive(Clone, Serialize)]
pub(crate) struct EntryValue {
    pub(crate) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) value: Option<String>,
    pub(crate) created_at: Timestamp,
    pub(crate) updated_at: Timestamp,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Visibility {
    All,
    Private,
    Selected,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EntryInput {
    repository: Option<String>,
    environment: Option<String>,
    organization: Option<String>,
    name: String,
    value: Option<String>,
    visibility: Option<Visibility>,
    #[serde(default)]
    repositories: Vec<String>,
}

pub(crate) fn register(r: &mut Registrar<'_>) {
    r.admin.kind("actions", seed_policy);
    r.admin
        .kind("actions_secret", |ctx, body| seed_entry(ctx, body, false));
    r.admin
        .kind("actions_variable", |ctx, body| seed_entry(ctx, body, true));
    r.admin.route(
        Method::GET,
        "/actions",
        Arc::new(|request| {
            Box::pin(async move {
                let result = request
                    .services
                    .store
                    .view(|tx| Ok(serde_json::json!({"auto_complete": tx.table::<Settings>()})));
                match result {
                    Ok(value) => json_response(http::StatusCode::OK, &value),
                    Err(error) => error_response(&error),
                }
            })
        }),
    );
    for (scope, place) in [
        ("repos/{owner}/{repo}", Place::Repo),
        ("orgs/{owner}", Place::Org),
        (
            "repos/{owner}/{repo}/environments/{environment}",
            Place::Environment,
        ),
    ] {
        for (kind, variable) in [("secrets", false), ("variables", true)] {
            let path = format!("/actions/{scope}/{kind}/{{name}}");
            for (method, delete) in [(Method::GET, false), (Method::DELETE, true)] {
                r.admin.route(
                    method,
                    &path,
                    Arc::new(move |request| {
                        Box::pin(async move { admin_entry(&request, place, variable, delete) })
                    }),
                );
            }
        }
    }
    r.rest
        .handle("actions/get-repo-secret", SECRETS, |ctx| get(ctx, false));
    r.rest
        .handle("actions/get-repo-variable", VARIABLES, |ctx| get(ctx, true));
    r.rest.handle("actions/list-repo-secrets", SECRETS, |ctx| {
        list(ctx, false, false)
    });
    r.rest
        .handle("actions/list-repo-variables", VARIABLES, |ctx| {
            list(ctx, true, false)
        });
    r.rest
        .handle("actions/list-repo-organization-secrets", SECRETS, |ctx| {
            list(ctx, false, true)
        });
    r.rest.handle(
        "actions/list-repo-organization-variables",
        VARIABLES,
        |ctx| list(ctx, true, true),
    );
}

#[derive(Clone, Copy)]
enum Place {
    Repo,
    Org,
    Environment,
}

fn seed_policy(ctx: &mut SeedCtx<'_>, body: serde_json::Value) -> Result<(), ApiError> {
    let policy: Policy =
        serde_json::from_value(body).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    if let Some(mode) = policy.auto_complete {
        *ctx.tx.table_mut::<Settings>().get_mut() = mode;
    }
    if let Some(key) = policy.oidc_signing_key {
        oidc::configure(&mut ctx.tx, &key)?;
    }
    Ok(())
}

pub(crate) fn find_org(tx: &Tx, name: &str) -> Result<i64, ApiError> {
    tx.table::<Accounts>()
        .by_login(name)
        .filter(|a| a.kind == AccountKind::Organization)
        .map(|a| a.id)
        .ok_or_else(ApiError::not_found)
}

fn find_repo<'a>(tx: &'a Tx, owner: &str, repo: &str) -> Result<&'a Repo, ApiError> {
    let account = tx
        .table::<Accounts>()
        .by_login(owner)
        .ok_or_else(ApiError::not_found)?;
    tx.table::<Repos>()
        .by_name(account.id, repo)
        .map(Arc::as_ref)
        .ok_or_else(ApiError::not_found)
}

/// The environment `name` of a repository, found without case as the environment routes find
/// it, or `404`.
pub(crate) fn find_environment(tx: &Tx, repo_id: i64, name: &str) -> Result<Owner, ApiError> {
    tx.table::<Environments>()
        .by_name(repo_id, name)
        .map(|e| Owner::Environment(e.id))
        .ok_or_else(ApiError::not_found)
}

fn resolve_repo<'a>(tx: &'a Tx, full_name: &str) -> Result<&'a Repo, ApiError> {
    let (owner, repo) = full_name
        .split_once('/')
        .ok_or_else(|| ApiError::unprocessable("A repository must be named as owner/repo"))?;
    find_repo(tx, owner, repo)
}

/// GitHub's rule for the name of a secret or a variable: ASCII letters, digits and `_`, not
/// starting with a digit or with `GITHUB_` in any case.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .get(..7)
            .is_some_and(|start| start.eq_ignore_ascii_case("GITHUB_"))
        && name
            .bytes()
            .enumerate()
            .all(|(i, c)| c == b'_' || c.is_ascii_alphabetic() || i > 0 && c.is_ascii_digit())
}

fn seed_entry(
    ctx: &mut SeedCtx<'_>,
    body: serde_json::Value,
    variable: bool,
) -> Result<(), ApiError> {
    let input: EntryInput =
        serde_json::from_value(body).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    if !valid_name(&input.name) || variable != input.value.is_some() {
        return Err(ApiError::unprocessable("Invalid Actions name or value"));
    }
    let (owner, visibility) = match (input.repository, input.environment, input.organization) {
        (Some(repo), environment, None) if input.visibility.is_none() => {
            let repo = resolve_repo(&ctx.tx, &repo)?.id;
            let owner = match environment {
                Some(name) => find_environment(&ctx.tx, repo, &name).map_err(|_| {
                    ApiError::unprocessable("The repository has no such environment")
                })?,
                None => Owner::Repo(repo),
            };
            (owner, None)
        }
        (None, None, Some(org)) => (
            Owner::Org(find_org(&ctx.tx, &org)?),
            Some(input.visibility.unwrap_or(Visibility::Private)),
        ),
        _ => {
            return Err(ApiError::unprocessable(
                "Choose a repository, an environment of a repository, or an organization",
            ));
        }
    };
    if visibility != Some(Visibility::Selected) && !input.repositories.is_empty() {
        return Err(ApiError::unprocessable(
            "Only selected visibility takes repositories",
        ));
    }
    let selected = input
        .repositories
        .iter()
        .map(|name| {
            let repo = resolve_repo(&ctx.tx, name)?;
            if repo.owner_id != owner.id() {
                return Err(ApiError::unprocessable(
                    "The organization does not own the selected repository",
                ));
            }
            Ok(repo.id)
        })
        .collect::<Result<_, _>>()?;
    let now = ctx.clock.now();
    let existing = ctx
        .tx
        .table::<Entries>()
        .by_key(&key(owner, variable, &input.name))
        .map(|entry| (entry.id, entry.value.created_at));
    let (id, created_at) = existing.unwrap_or_else(|| (ctx.tx.next_id(), now));
    let value = EntryValue {
        name: input.name.to_ascii_uppercase(),
        value: input.value,
        created_at,
        updated_at: now,
    };
    ctx.tx.table_mut::<Entries>().replace(Entry {
        id,
        owner,
        variable,
        visibility,
        selected,
        value,
    })?;
    Ok(())
}

/// The index key of an entry: names match without case.
pub(crate) fn key(owner: Owner, variable: bool, name: &str) -> String {
    format!(
        "{}:{}:{variable}:{}",
        owner.tag(),
        owner.id(),
        name.to_ascii_uppercase()
    )
}

fn admin_entry(
    request: &AdminRequest,
    place: Place,
    variable: bool,
    delete: bool,
) -> hubdouble_admin::AdminResponse {
    let storage = &request.services.store;
    let find = |tx: &Tx| {
        let params = &request.params;
        let param = |name| params.get(name).ok_or_else(ApiError::not_found);
        let owner = match place {
            Place::Org => Owner::Org(find_org(tx, param("owner")?)?),
            Place::Repo => Owner::Repo(find_repo(tx, param("owner")?, param("repo")?)?.id),
            Place::Environment => {
                let repo = find_repo(tx, param("owner")?, param("repo")?)?.id;
                find_environment(tx, repo, param("environment")?)?
            }
        };
        let found = tx
            .table::<Entries>()
            .by_key(&key(owner, variable, param("name")?))
            .ok_or_else(ApiError::not_found)?;
        Ok(Arc::clone(found))
    };
    if delete {
        return match storage.update(|tx| {
            let entry = find(tx)?;
            tx.table_mut::<Entries>().remove(entry.id);
            Ok(())
        }) {
            Ok(()) => {
                let mut response = hubdouble_admin::AdminResponse::default();
                *response.status_mut() = http::StatusCode::NO_CONTENT;
                response
            }
            Err(error) => error_response(&error),
        };
    }
    match storage.view(find) {
        Ok(entry) => json_response(http::StatusCode::OK, &entry.value),
        Err(error) => error_response(&error),
    }
}

/// Refuses a caller without access to the repository, with the permission GitHub names.
pub(crate) fn collaborator(
    ctx: &Ctx<'_>,
    repo: &Repo,
    permission: &'static str,
) -> Result<(), ApiError> {
    let has_access = match ctx.actor() {
        Actor::Anonymous => return Err(ApiError::unauthorized()),
        Actor::User { user, .. } => hubdouble_auth::repo_role(ctx.tx(), user.id, repo).is_some(),
        Actor::Installation {
            installation,
            token,
            ..
        } => {
            installation.account_id == repo.owner_id
                && (installation.repository_selection == RepositorySelection::All
                    || installation.repo_ids.contains(&repo.id))
                && token
                    .repo_ids
                    .as_ref()
                    .is_none_or(|ids| ids.contains(&repo.id))
        }
        Actor::App { .. } => false,
    };
    if !has_access {
        return Err(
            ApiError::forbidden("Repository collaborator access required").with_header(
                "X-Accepted-GitHub-Permissions",
                format!("{permission}=read"),
            ),
        );
    }
    Ok(())
}

fn permission(variable: bool) -> &'static str {
    if variable {
        "actions_variables"
    } else {
        "secrets"
    }
}

fn get(ctx: &Ctx<'_>, variable: bool) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    collaborator(ctx, repo, permission(variable))?;
    let name = ctx.param(if variable { "name" } else { "secret_name" })?;
    let entry = ctx
        .tx()
        .table::<Entries>()
        .by_key(&key(Owner::Repo(repo.id), variable, name))
        .ok_or_else(ApiError::not_found)?;
    Reply::json(&entry.value)
}

/// The entries of one kind of an owner that `shown` keeps, in GitHub's name order.
pub(crate) fn entries_of(
    tx: &Tx,
    owner: Owner,
    variable: bool,
    shown: impl Fn(&Entry) -> bool,
) -> Vec<&Arc<Entry>> {
    let mut items: Vec<_> = tx
        .table::<Entries>()
        .children(owner.id())
        .filter(|entry| entry.owner == owner && entry.variable == variable && shown(entry))
        .collect();
    items.sort_unstable_by(|a, b| a.value.name.cmp(&b.value.name));
    items
}

/// One page of `items`, with `total_count` and the `Link` header: GitHub pages variables by
/// 10, at most 30, and secrets by 30, at most 100.
pub(crate) fn entry_page<T: Serialize>(
    ctx: &Ctx<'_>,
    variable: bool,
    items: &[T],
) -> Result<Reply, ApiError> {
    let (params, key) = if variable {
        (ctx.page_params_sized(10, 30)?, "variables")
    } else {
        (ctx.page_params()?, "secrets")
    };
    crate::page_of(ctx, key, params, items)
}

fn list(ctx: &Ctx<'_>, variable: bool, org: bool) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    collaborator(ctx, repo, permission(variable))?;
    let owner = if org {
        Owner::Org(repo.owner_id)
    } else {
        Owner::Repo(repo.id)
    };
    let items: Vec<_> = entries_of(ctx.tx(), owner, variable, |e| applies(e, repo))
        .into_iter()
        .map(|entry| &entry.value)
        .collect();
    entry_page(ctx, variable, &items)
}

fn applies(entry: &Entry, repo: &Repo) -> bool {
    match entry.visibility {
        None | Some(Visibility::All) => true,
        Some(Visibility::Private) => repo.is_private(),
        Some(Visibility::Selected) => entry.selected.contains(&repo.id),
    }
}
