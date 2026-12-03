use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use http::StatusCode;
use hubdouble_auth::{Actor, can_see};
use hubdouble_model::{ApiError, FieldError, Grant, Repo, Requirement, Scope, TokenKind};
use hubdouble_rest::{Ctx, Registry, Reply, selected_repositories};
use hubdouble_store::{Accounts, Installations, Repos, Tx};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::configuration::{
    Entries, Entry, EntryValue, Owner, Place, Visibility, admin, collaborator, covers, entries_of,
    entry_page, find_environment, find_org, key, valid_name,
};

const REPO_WRITE: Requirement = crate::repository(&[Grant::write("actions_variables")]);
const ENVIRONMENT_READ: Requirement = crate::repository(&[Grant::read("environments")]);
const ENVIRONMENT_WRITE: Requirement = crate::repository(&[Grant::write("environments")]);
const ORG_READ: Requirement = Requirement {
    scope: Scope::Org,
    any_of: &[Grant::read("organization_actions_variables")],
    all_of: &[],
    scopes: &["admin:org"],
};
const ORG_WRITE: Requirement = Requirement {
    any_of: &[Grant::write("organization_actions_variables")],
    ..ORG_READ
};

pub(crate) const MOST_BYTES: usize = 48 * 1024;

pub(crate) fn register(rest: &mut Registry) {
    rest.handle("actions/create-repo-variable", REPO_WRITE, |ctx| {
        create(ctx, Place::Repo)
    });
    rest.handle("actions/update-repo-variable", REPO_WRITE, |ctx| {
        update(ctx, Place::Repo)
    });
    rest.handle("actions/delete-repo-variable", REPO_WRITE, |ctx| {
        delete(ctx, Place::Repo, true)
    });
    rest.handle(
        "actions/list-environment-variables",
        ENVIRONMENT_READ,
        |ctx| list(ctx, Place::Environment, true),
    );
    rest.handle(
        "actions/get-environment-variable",
        ENVIRONMENT_READ,
        |ctx| get(ctx, Place::Environment, true),
    );
    rest.handle(
        "actions/create-environment-variable",
        ENVIRONMENT_WRITE,
        |ctx| create(ctx, Place::Environment),
    );
    rest.handle(
        "actions/update-environment-variable",
        ENVIRONMENT_WRITE,
        |ctx| update(ctx, Place::Environment),
    );
    rest.handle(
        "actions/delete-environment-variable",
        ENVIRONMENT_WRITE,
        |ctx| delete(ctx, Place::Environment, true),
    );
    rest.handle("actions/list-org-variables", ORG_READ, |ctx| {
        list(ctx, Place::Org, true)
    });
    rest.handle("actions/get-org-variable", ORG_READ, |ctx| {
        get(ctx, Place::Org, true)
    });
    rest.handle("actions/create-org-variable", ORG_WRITE, |ctx| {
        create(ctx, Place::Org)
    });
    rest.handle("actions/update-org-variable", ORG_WRITE, |ctx| {
        update(ctx, Place::Org)
    });
    rest.handle("actions/delete-org-variable", ORG_WRITE, |ctx| {
        delete(ctx, Place::Org, true)
    });
    rest.handle(
        "actions/list-selected-repos-for-org-variable",
        ORG_READ,
        |ctx| selected_repos(ctx, true),
    );
    rest.handle(
        "actions/set-selected-repos-for-org-variable",
        ORG_WRITE,
        |ctx| set_selected(ctx, true),
    );
    rest.handle(
        "actions/add-selected-repo-to-org-variable",
        ORG_WRITE,
        |ctx| change_selected(ctx, true, true),
    );
    rest.handle(
        "actions/remove-selected-repo-from-org-variable",
        ORG_WRITE,
        |ctx| change_selected(ctx, true, false),
    );
}

pub(crate) fn owner(
    ctx: &Ctx<'_>,
    place: Place,
    write: bool,
    variable: bool,
) -> Result<Owner, ApiError> {
    let permission = match place {
        Place::Repo if variable => "actions_variables",
        Place::Repo => "secrets",
        Place::Environment => "environments",
        Place::Org => return Ok(Owner::Org(find_org(ctx.tx(), ctx.param("org")?)?)),
    };
    let repo = ctx.repo()?;
    if let Place::Environment = place {
        let owner = find_environment(ctx.tx(), repo.id, ctx.param("environment_name")?)?;
        admin(ctx, repo, permission, write)?;
        collaborator(ctx, repo, permission, write)?;
        return Ok(owner);
    }
    collaborator(ctx, repo, permission, write)?;
    Ok(Owner::Repo(repo.id))
}

fn reaches(tx: &Tx, actor: &Actor, repo: &Repo) -> bool {
    can_see(tx, actor, repo)
        && match actor {
            Actor::Installation {
                installation,
                token,
                ..
            } => covers(installation, token, repo),
            Actor::User { token, .. } => {
                match token.app_id.filter(|_| token.kind == TokenKind::User) {
                    Some(app) => tx
                        .table::<Installations>()
                        .of(app, repo.owner_id)
                        .is_some_and(|i| i.suspended_at.is_none() && covers(i, token, repo)),
                    None => true,
                }
            }
            Actor::Anonymous | Actor::App { .. } => true,
        }
}

pub(crate) fn name_param(ctx: &Ctx<'_>, variable: bool) -> Result<String, ApiError> {
    ctx.param(if variable { "name" } else { "secret_name" })
        .map(str::to_owned)
}

fn found(ctx: &Ctx<'_>, owner: &Owner, variable: bool) -> Result<Arc<Entry>, ApiError> {
    ctx.tx()
        .table::<Entries>()
        .by_key(&key(owner, variable, &name_param(ctx, variable)?))
        .cloned()
        .ok_or_else(ApiError::not_found)
}

#[derive(Serialize)]
struct OrgEntry<'a> {
    #[serde(flatten)]
    value: &'a EntryValue,
    visibility: Visibility,
    #[serde(skip_serializing_if = "Option::is_none")]
    selected_repositories_url: Option<String>,
}

fn org_entry<'a>(ctx: &Ctx<'_>, org: &str, entry: &'a Entry) -> OrgEntry<'a> {
    let visibility = entry.visibility.unwrap_or(Visibility::Private);
    let kind = if entry.variable {
        "variables"
    } else {
        "secrets"
    };
    OrgEntry {
        value: &entry.value,
        visibility,
        selected_repositories_url: (visibility == Visibility::Selected).then(|| {
            format!(
                "{}/orgs/{org}/actions/{kind}/{}/repositories",
                ctx.urls().api,
                entry.value.name
            )
        }),
    }
}

fn org_login(tx: &Tx, owner: &Owner) -> Result<String, ApiError> {
    tx.table::<Accounts>()
        .get(owner.id())
        .map(|a| a.login.clone())
        .ok_or_else(ApiError::not_found)
}

pub(crate) fn get(ctx: &mut Ctx<'_>, place: Place, variable: bool) -> Result<Reply, ApiError> {
    let owner = owner(ctx, place, false, variable)?;
    let entry = found(ctx, &owner, variable)?;
    match place {
        Place::Org => {
            let org = org_login(ctx.tx(), &owner)?;
            Reply::json(&org_entry(ctx, &org, &entry))
        }
        Place::Repo | Place::Environment => Reply::json(&entry.value),
    }
}

pub(crate) fn list(ctx: &mut Ctx<'_>, place: Place, variable: bool) -> Result<Reply, ApiError> {
    let owner = owner(ctx, place, false, variable)?;
    let entries = entries_of(ctx.tx(), &owner, variable, |_| true);
    match place {
        Place::Org => {
            let org = org_login(ctx.tx(), &owner)?;
            entry_page(ctx, variable, &entries, |e| org_entry(ctx, &org, e))
        }
        Place::Repo | Place::Environment => entry_page(ctx, variable, &entries, |e| &e.value),
    }
}

#[derive(Deserialize)]
struct Body {
    name: Option<String>,
    value: Option<String>,
    visibility: Option<Visibility>,
    selected_repository_ids: Option<Vec<i64>>,
}

#[derive(Deserialize)]
struct Selection {
    selected_repository_ids: Vec<i64>,
}

pub(crate) fn invalid_request(detail: impl std::fmt::Display) -> ApiError {
    ApiError::unprocessable(format!("Invalid request.\n\n{detail}"))
}

fn fields(place: Place) -> &'static [&'static str] {
    match place {
        Place::Org => &["name", "value", "visibility", "selected_repository_ids"],
        Place::Repo | Place::Environment => &["name", "value"],
    }
}

fn beyond_reach_kept(
    tx: &Tx,
    actor: &Actor,
    org: i64,
    mut selected: Vec<i64>,
    had: &[i64],
) -> Vec<i64> {
    for id in had {
        let out_of_reach = tx
            .table::<Repos>()
            .get(*id)
            .is_some_and(|r| r.owner_id == org && !reaches(tx, actor, r));
        if out_of_reach {
            selected.push(*id);
        }
    }
    selected
}

pub(crate) fn object_body<T: DeserializeOwned>(
    ctx: &Ctx<'_>,
    known: &[&str],
) -> Result<T, ApiError> {
    let mut fields: Map<String, Value> = ctx.body()?;
    fields.retain(|name, _| known.contains(&name.as_str()));
    if let Some((name, _)) = fields.iter().find(|(_, v)| v.is_null()) {
        return Err(invalid_request(format!(
            "For '{name}', nil is not allowed."
        )));
    }
    serde_json::from_value(Value::Object(fields)).map_err(invalid_request)
}

pub(crate) fn field_error(
    variable: bool,
    field: &str,
    code: &str,
    message: Option<String>,
) -> ApiError {
    let resource = if variable {
        "ActionsVariable"
    } else {
        "ActionsSecret"
    };
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: resource.to_owned(),
        field: field.to_owned(),
        code: code.to_owned(),
        message,
        value: None,
    })
}

pub(crate) fn checked_name(name: &str, variable: bool) -> Result<String, ApiError> {
    if valid_name(name) {
        Ok(name.to_ascii_uppercase())
    } else {
        Err(field_error(variable, "name", "invalid", None))
    }
}

fn checked_value(value: String) -> Result<String, ApiError> {
    if value.len() > MOST_BYTES {
        return Err(field_error(
            true,
            "value",
            "invalid",
            Some(format!("is larger than {MOST_BYTES} bytes")),
        ));
    }
    Ok(value)
}

fn checked_repos(
    tx: &Tx,
    actor: &Actor,
    org: i64,
    ids: &[i64],
    variable: bool,
) -> Result<Vec<i64>, ApiError> {
    let mut seen = HashSet::with_capacity(ids.len());
    let mut checked = Vec::with_capacity(ids.len());
    for id in ids {
        if !seen.insert(*id) {
            continue;
        }
        if tx
            .table::<Repos>()
            .get(*id)
            .is_none_or(|r| r.owner_id != org || !reaches(tx, actor, r))
        {
            return Err(field_error(
                variable,
                "selected_repository_ids",
                "invalid",
                None,
            ));
        }
        checked.push(*id);
    }
    Ok(checked)
}

pub(crate) fn org_access(
    ctx: &Ctx<'_>,
    org: i64,
    variable: bool,
    (visibility, ids): (Option<Visibility>, Option<&[i64]>),
    had: Option<(Visibility, &[i64])>,
) -> Result<(Visibility, Vec<i64>), ApiError> {
    let visibility = visibility
        .or(had.map(|(v, _)| v))
        .ok_or_else(|| field_error(variable, "visibility", "missing_field", None))?;
    let selected = match (visibility, ids) {
        (Visibility::Selected, Some(ids)) => beyond_reach_kept(
            ctx.tx(),
            ctx.actor(),
            org,
            checked_repos(ctx.tx(), ctx.actor(), org, ids, variable)?,
            had.map_or(&[], |(_, ids)| ids),
        ),
        (Visibility::Selected, None) => had.map_or_else(Vec::new, |(_, ids)| ids.to_vec()),
        (_, Some(ids)) if !ids.is_empty() => {
            return Err(field_error(
                variable,
                "selected_repository_ids",
                "invalid",
                None,
            ));
        }
        (_, _) => Vec::new(),
    };
    Ok((visibility, selected))
}

fn create(ctx: &mut Ctx<'_>, place: Place) -> Result<Reply, ApiError> {
    let owner = owner(ctx, place, true, true)?;
    let mut body: Body = object_body(ctx, fields(place))?;
    let name = body
        .name
        .as_deref()
        .ok_or_else(|| field_error(true, "name", "missing_field", None))?;
    let name = checked_name(name, true)?;
    let value = body
        .value
        .take()
        .ok_or_else(|| field_error(true, "value", "missing_field", None))?;
    let value = checked_value(value)?;
    let (visibility, selected) = match place {
        Place::Org => {
            let sent = (body.visibility, body.selected_repository_ids.as_deref());
            let (visibility, selected) = org_access(ctx, owner.id(), true, sent, None)?;
            (Some(visibility), selected)
        }
        Place::Repo | Place::Environment => (None, Vec::new()),
    };
    if ctx
        .tx()
        .table::<Entries>()
        .by_key(&key(&owner, true, &name))
        .is_some()
    {
        return Err(ApiError::conflict("Already exists"));
    }
    let held = ctx
        .tx()
        .table::<Entries>()
        .children(owner.id())
        .filter(|e| e.owner == owner && e.variable)
        .count();
    if held >= owner.most() {
        return Err(field_error(
            true,
            "name",
            "custom",
            Some(format!("can hold at most {} variables", owner.most())),
        ));
    }
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let id = tx.next_id();
    tx.table_mut::<Entries>().insert(Entry {
        id,
        owner,
        variable: true,
        visibility,
        selected,
        value: EntryValue {
            name,
            value: Some(value),
            created_at: now,
            updated_at: now,
        },
    })?;
    Ok(Reply::json(&json!({}))?.status(StatusCode::CREATED))
}

fn update(ctx: &mut Ctx<'_>, place: Place) -> Result<Reply, ApiError> {
    let owner = owner(ctx, place, true, true)?;
    let entry = found(ctx, &owner, true)?;
    let mut body: Body = object_body(ctx, fields(place))?;
    let mut changed = (*entry).clone();
    if let Some(name) = body.name.as_deref() {
        let name = checked_name(name, true)?;
        if name != entry.value.name
            && ctx
                .tx()
                .table::<Entries>()
                .by_key(&key(&owner, true, &name))
                .is_some()
        {
            return Err(field_error(true, "name", "already_exists", None));
        }
        changed.value.name = name;
    }
    if let Some(value) = body.value.take() {
        changed.value.value = Some(checked_value(value)?);
    }
    if let Place::Org = place {
        let had = entry.visibility.map(|v| (v, entry.selected.as_slice()));
        let sent = (body.visibility, body.selected_repository_ids.as_deref());
        let (visibility, selected) = org_access(ctx, owner.id(), true, sent, had)?;
        changed.visibility = Some(visibility);
        changed.selected = selected;
    }
    changed.value.updated_at = ctx.now();
    ctx.tx_mut()?.table_mut::<Entries>().replace(changed)?;
    Ok(Reply::empty())
}

pub(crate) fn delete(ctx: &mut Ctx<'_>, place: Place, variable: bool) -> Result<Reply, ApiError> {
    let owner = owner(ctx, place, true, variable)?;
    let entry = found(ctx, &owner, variable)?;
    ctx.tx_mut()?.table_mut::<Entries>().remove(entry.id);
    Ok(Reply::empty())
}

fn selecting(
    ctx: &Ctx<'_>,
    variable: bool,
    conflicts: bool,
) -> Result<(Owner, Arc<Entry>), ApiError> {
    let owner = Owner::Org(find_org(ctx.tx(), ctx.param("org")?)?);
    let entry = found(ctx, &owner, variable)?;
    if conflicts && entry.visibility != Some(Visibility::Selected) {
        return Err(ApiError::conflict("The visibility is not selected"));
    }
    Ok((owner, entry))
}

pub(crate) fn selected_repos(ctx: &mut Ctx<'_>, variable: bool) -> Result<Reply, ApiError> {
    let (owner, entry) = selecting(ctx, variable, variable)?;
    let tx = ctx.tx();
    let shown: BTreeSet<i64> = entry
        .selected
        .iter()
        .filter_map(|id| tx.table::<Repos>().get(*id))
        .filter(|r| r.owner_id == owner.id() && reaches(tx, ctx.actor(), r))
        .map(|r| r.id)
        .collect();
    selected_repositories(ctx, &shown)
}

pub(crate) fn set_selected(ctx: &mut Ctx<'_>, variable: bool) -> Result<Reply, ApiError> {
    let (owner, entry) = selecting(ctx, variable, variable)?;
    let body: Selection = object_body(ctx, &["selected_repository_ids"])?;
    if entry.visibility != Some(Visibility::Selected) {
        return Ok(Reply::empty());
    }
    let selected = checked_repos(
        ctx.tx(),
        ctx.actor(),
        owner.id(),
        &body.selected_repository_ids,
        variable,
    )?;
    let mut changed = (*entry).clone();
    changed.selected =
        beyond_reach_kept(ctx.tx(), ctx.actor(), owner.id(), selected, &entry.selected);
    ctx.tx_mut()?.table_mut::<Entries>().replace(changed)?;
    Ok(Reply::empty())
}

pub(crate) fn change_selected(
    ctx: &mut Ctx<'_>,
    variable: bool,
    add: bool,
) -> Result<Reply, ApiError> {
    let (owner, entry) = selecting(ctx, variable, true)?;
    let repo = ctx.param_i64("repository_id")?;
    if ctx
        .tx()
        .table::<Repos>()
        .get(repo)
        .is_none_or(|r| r.owner_id != owner.id() || !reaches(ctx.tx(), ctx.actor(), r))
    {
        return Err(ApiError::not_found());
    }
    if entry.selected.contains(&repo) == add {
        return Ok(Reply::empty());
    }
    let mut changed = (*entry).clone();
    changed.selected.retain(|id| *id != repo);
    if add {
        changed.selected.push(repo);
    }
    ctx.tx_mut()?.table_mut::<Entries>().replace(changed)?;
    Ok(Reply::empty())
}
