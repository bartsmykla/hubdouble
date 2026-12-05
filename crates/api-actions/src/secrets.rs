use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::StatusCode;
use hubdouble_model::{
    ApiError, Grant, Requirement, SEAL_SEED, Scope, SealKey, SecretFamily, SecretOwner,
};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Environments, Tx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::configuration::{Entries, Entry, EntryValue, Owner, Place, Visibility, key};
use crate::variables::{
    self, MOST_BYTES, checked_name, field_error, invalid_request, name_param, object_body,
    org_access,
};

const REPO_KEY: Requirement = Requirement {
    scopes: &[],
    ..crate::repository(&[Grant::read("secrets")])
};
const REPO_WRITE: Requirement = crate::repository(&[Grant::write("secrets")]);
const ENVIRONMENT_KEY: Requirement = Requirement {
    scopes: &[],
    ..crate::repository(&[Grant::read("environments")])
};
const ENVIRONMENT_READ: Requirement = Requirement {
    scopes: &["repo"],
    ..crate::repository(&[Grant::read("environments")])
};
const ENVIRONMENT_WRITE: Requirement = crate::repository(&[Grant::write("environments")]);
const ORG_READ: Requirement = Requirement {
    scope: Scope::Org,
    any_of: &[Grant::read("organization_secrets")],
    all_of: &[],
    scopes: &["admin:org"],
};
const ORG_WRITE: Requirement = Requirement {
    any_of: &[Grant::write("organization_secrets")],
    ..ORG_READ
};

const SEAL_OVERHEAD: usize = 48;

pub(crate) fn register(rest: &mut Registry) {
    rest.handle("actions/get-repo-public-key", REPO_KEY, |ctx| {
        public_key(ctx, Place::Repo)
    });
    rest.handle("actions/create-or-update-repo-secret", REPO_WRITE, |ctx| {
        put(ctx, Place::Repo)
    });
    rest.handle("actions/delete-repo-secret", REPO_WRITE, |ctx| {
        variables::delete(ctx, Place::Repo, false)
    });
    rest.handle(
        "actions/get-environment-public-key",
        ENVIRONMENT_KEY,
        |ctx| public_key(ctx, Place::Environment),
    );
    rest.handle(
        "actions/list-environment-secrets",
        ENVIRONMENT_READ,
        |ctx| variables::list(ctx, Place::Environment, false),
    );
    rest.handle("actions/get-environment-secret", ENVIRONMENT_READ, |ctx| {
        variables::get(ctx, Place::Environment, false)
    });
    rest.handle(
        "actions/create-or-update-environment-secret",
        ENVIRONMENT_WRITE,
        |ctx| put(ctx, Place::Environment),
    );
    rest.handle(
        "actions/delete-environment-secret",
        ENVIRONMENT_WRITE,
        |ctx| variables::delete(ctx, Place::Environment, false),
    );
    rest.handle("actions/get-org-public-key", ORG_READ, |ctx| {
        public_key(ctx, Place::Org)
    });
    rest.handle("actions/list-org-secrets", ORG_READ, |ctx| {
        variables::list(ctx, Place::Org, false)
    });
    rest.handle("actions/get-org-secret", ORG_READ, |ctx| {
        variables::get(ctx, Place::Org, false)
    });
    rest.handle("actions/create-or-update-org-secret", ORG_WRITE, |ctx| {
        put(ctx, Place::Org)
    });
    rest.handle("actions/delete-org-secret", ORG_WRITE, |ctx| {
        variables::delete(ctx, Place::Org, false)
    });
    rest.handle(
        "actions/list-selected-repos-for-org-secret",
        ORG_READ,
        |ctx| variables::selected_repos(ctx, false),
    );
    rest.handle(
        "actions/set-selected-repos-for-org-secret",
        ORG_WRITE,
        |ctx| variables::set_selected(ctx, false),
    );
    rest.handle(
        "actions/add-selected-repo-to-org-secret",
        ORG_WRITE,
        |ctx| variables::change_selected(ctx, false, true),
    );
    rest.handle(
        "actions/remove-selected-repo-from-org-secret",
        ORG_WRITE,
        |ctx| variables::change_selected(ctx, false, false),
    );
}

fn seal_key(tx: &Tx, owner: &Owner) -> Result<SealKey, ApiError> {
    Ok(match owner {
        Owner::Repo(id) => {
            SealKey::derive(SEAL_SEED, SecretFamily::Actions, SecretOwner::Repo(*id))
        }
        Owner::Org(id) => SealKey::derive(SEAL_SEED, SecretFamily::Actions, SecretOwner::Org(*id)),
        Owner::Environment(repo, name) => {
            let environment = tx
                .table::<Environments>()
                .by_name(*repo, name)
                .ok_or_else(ApiError::not_found)?;
            let seed = [SEAL_SEED, &environment.id.to_be_bytes()].concat();
            SealKey::derive(
                &seed,
                SecretFamily::Actions,
                SecretOwner::Environment { repo: *repo, name },
            )
        }
    })
}

#[derive(Serialize)]
struct PublicKey<'a> {
    key_id: &'a str,
    key: &'a str,
}

fn public_key(ctx: &mut Ctx<'_>, place: Place) -> Result<Reply, ApiError> {
    let owner = variables::owner(ctx, place, false, false)?;
    let key = seal_key(ctx.tx(), &owner)?;
    Reply::json(&PublicKey {
        key_id: key.key_id(),
        key: key.key(),
    })
}

#[derive(Deserialize)]
struct Body {
    encrypted_value: Option<Value>,
    key_id: Option<String>,
    visibility: Option<Visibility>,
    selected_repository_ids: Option<Vec<i64>>,
}

fn supplied<T>(field: &str, value: Option<T>) -> Result<T, ApiError> {
    value.ok_or_else(|| invalid_request(format!("\"{field}\" wasn't supplied.")))
}

fn too_large() -> ApiError {
    field_error(
        false,
        "encrypted_value",
        "invalid",
        Some(format!("is larger than {MOST_BYTES} bytes")),
    )
}

fn most(owner: &Owner) -> usize {
    match owner {
        Owner::Org(_) => 1000,
        Owner::Repo(_) | Owner::Environment(..) => 100,
    }
}

fn read_body(ctx: &Ctx<'_>, place: Place) -> Result<(Body, String), ApiError> {
    let known: &[&str] = match place {
        Place::Org => &[
            "encrypted_value",
            "key_id",
            "visibility",
            "selected_repository_ids",
        ],
        Place::Repo | Place::Environment => &["encrypted_value", "key_id"],
    };
    let mut body: Body = object_body(ctx, known).map_err(|error| {
        if error.status == 422 {
            invalid_request("The body is not an object of the documented fields.")
        } else {
            error
        }
    })?;
    let Value::String(encrypted_value) = supplied("encrypted_value", body.encrypted_value.take())?
    else {
        return Err(invalid_request(
            "Invalid property /encrypted_value: is not of type `string`.",
        ));
    };
    Ok((body, encrypted_value))
}

fn checked_encoding(encrypted_value: &str) -> Result<(), ApiError> {
    if encrypted_value.len() > (MOST_BYTES + SEAL_OVERHEAD).div_ceil(3) * 4 {
        return Err(too_large());
    }
    if STANDARD
        .decode(encrypted_value)
        .map_or(true, |bytes| bytes.is_empty())
    {
        return Err(invalid_request(
            "Invalid property /encrypted_value: does not match the base64 pattern.",
        ));
    }
    Ok(())
}

fn put(ctx: &mut Ctx<'_>, place: Place) -> Result<Reply, ApiError> {
    let owner = variables::owner(ctx, place, true, false)?;
    let (body, encrypted_value) = read_body(ctx, place)?;
    let key_id = supplied("key_id", body.key_id)?;
    let visibility = match place {
        Place::Org => Some(supplied("visibility", body.visibility)?),
        Place::Repo | Place::Environment => None,
    };
    let name = checked_name(&name_param(ctx, false)?, false)?;
    checked_encoding(&encrypted_value)?;
    let sealed = seal_key(ctx.tx(), &owner)?.check(&key_id, &encrypted_value)?;
    if sealed.len().saturating_sub(SEAL_OVERHEAD) > MOST_BYTES {
        return Err(too_large());
    }
    let existing = ctx
        .tx()
        .table::<Entries>()
        .by_key(&key(&owner, false, &name))
        .cloned();
    let access = match visibility {
        Some(visibility) => {
            let had = existing
                .as_ref()
                .and_then(|e| e.visibility.map(|v| (v, e.selected.as_slice())));
            let ids = body.selected_repository_ids.as_deref().unwrap_or(&[]);
            let sent = (Some(visibility), Some(ids));
            Some(org_access(ctx, owner.id(), false, sent, had)?)
        }
        None => None,
    };
    let (visibility, selected) = match access {
        Some((visibility, selected)) => (Some(visibility), selected),
        None => (None, Vec::new()),
    };
    let now = ctx.now();
    if let Some(entry) = existing {
        let mut changed = (*entry).clone();
        changed.visibility = visibility;
        changed.selected = selected;
        changed.value.updated_at = now;
        ctx.tx_mut()?.table_mut::<Entries>().replace(changed)?;
        return Ok(Reply::empty());
    }
    let held = ctx
        .tx()
        .table::<Entries>()
        .children(owner.id())
        .filter(|e| e.owner == owner && !e.variable)
        .count();
    if held >= most(&owner) {
        return Err(field_error(
            false,
            "name",
            "custom",
            Some(format!("can hold at most {} secrets", most(&owner))),
        ));
    }
    let tx = ctx.tx_mut()?;
    let id = tx.next_id();
    tx.table_mut::<Entries>().insert(Entry {
        id,
        owner,
        variable: false,
        visibility,
        selected,
        value: EntryValue {
            name,
            value: None,
            created_at: now,
            updated_at: now,
        },
    })?;
    Ok(Reply::json(&json!({}))?.status(StatusCode::CREATED))
}
