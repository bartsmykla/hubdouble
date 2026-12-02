use std::sync::Arc;

use http::StatusCode;
use hubdouble_admin::Registrar;
use hubdouble_model::{
    Account, AccountKind, ApiError, Collaborator, FieldError, Grant, MembershipState, Repo,
    RepoRole, Requirement, Scope,
};
use hubdouble_render::{SimpleUser, Urls};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Memberships, Repos, Tx, TxMut};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::invitations::{self, render, sender};

const WRITE: Requirement = Requirement {
    any_of: &[Grant::write("administration")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

pub(crate) fn register(r: &mut Registrar<'_>) {
    r.rest.handle("repos/add-collaborator", WRITE, add);
    r.rest.handle("repos/remove-collaborator", WRITE, remove);
}

pub(crate) fn owner_refused() -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "Repository".to_owned(),
        field: "collaborator".to_owned(),
        code: "custom".to_owned(),
        message: Some("Repository owner cannot be a collaborator".to_owned()),
        value: None,
    })
}

fn unknown_permission() -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "Repository".to_owned(),
        field: "permission".to_owned(),
        code: "invalid".to_owned(),
        message: None,
        value: None,
    })
}

fn named_role(name: &str) -> Option<RepoRole> {
    match name {
        "pull" | "read" => Some(RepoRole::Read),
        "triage" => Some(RepoRole::Triage),
        "push" | "write" => Some(RepoRole::Write),
        "maintain" => Some(RepoRole::Maintain),
        "admin" => Some(RepoRole::Admin),
        _ => None,
    }
}

fn legacy(role: RepoRole) -> &'static str {
    match role {
        RepoRole::Read | RepoRole::Triage => "read",
        RepoRole::Write | RepoRole::Maintain => "write",
        RepoRole::Admin => "admin",
    }
}

fn person<'t>(tx: &'t Tx, login: &str) -> Result<&'t Arc<Account>, ApiError> {
    tx.table::<Accounts>()
        .by_login(login)
        .filter(|a| a.kind != AccountKind::Organization)
        .ok_or_else(ApiError::not_found)
}

fn direct_role(repo: &Repo, user_id: i64) -> Option<RepoRole> {
    repo.collaborators
        .iter()
        .find(|c| c.user_id == user_id)
        .map(|c| c.role)
}

fn org_member(tx: &Tx, repo: &Repo, user_id: i64) -> bool {
    tx.table::<Memberships>()
        .of(repo.owner_id, user_id)
        .is_some_and(|m| m.state == MembershipState::Active)
}

pub(crate) fn grant(
    tx: &mut TxMut<'_>,
    repo: &Repo,
    user: &Account,
    role: Option<RepoRole>,
    sender_id: i64,
) -> Result<Option<RepoRole>, ApiError> {
    let before = direct_role(repo, user.id);
    if before == role {
        return Ok(before);
    }
    let mut updated = repo.clone();
    updated.collaborators.retain(|c| c.user_id != user.id);
    if let Some(role) = role {
        updated.collaborators.push(Collaborator {
            user_id: user.id,
            role,
        });
    }
    tx.table_mut::<Repos>().replace(updated)?;
    let urls = Urls::new(tx.config(), "");
    let mut payload = Map::new();
    payload.insert("member".to_owned(), json!(SimpleUser::new(&urls, user)));
    let action = match (before, role) {
        (None, Some(after)) => {
            let to = legacy(after);
            if to != "read" {
                payload.insert("changes".to_owned(), json!({"permission": {"to": to}}));
            }
            "added"
        }
        (Some(old), Some(_)) => {
            payload.insert(
                "changes".to_owned(),
                json!({"old_permission": {"from": legacy(old)}}),
            );
            "edited"
        }
        (Some(_), None) => "removed",
        (None, None) => return Ok(before),
    };
    crate::emit(tx, "member", action, repo.id, sender_id, payload);
    Ok(before)
}

#[derive(Deserialize)]
struct Add {
    #[serde(default, deserialize_with = "crate::deploy_keys::present")]
    permission: Option<String>,
}

fn add(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let user = person(ctx.tx(), ctx.param("username")?)?.clone();
    invitations::object_body(ctx)?;
    let body: Add = ctx.body()?;
    if user.id == repo.owner_id {
        return Err(owner_refused());
    }
    let org_owned = crate::owner(ctx.tx(), &repo)?.kind == AccountKind::Organization;
    let asked = match body.permission.as_deref() {
        Some(name) if org_owned => Some(named_role(name).ok_or_else(unknown_permission)?),
        _ => None,
    };
    let by = sender(ctx)?;
    if let Some(held) = direct_role(&repo, user.id) {
        let tx = ctx.tx_mut()?;
        invitations::withdraw(tx, repo.id, user.id);
        if let Some(role) = asked.filter(|r| *r != held) {
            grant(tx, &repo, &user, Some(role), by.id)?;
        }
        return Ok(Reply::empty());
    }
    let has_access = hubdouble_auth::repo_role(ctx.tx(), user.id, &repo).is_some();
    if has_access || org_owned && org_member(ctx.tx(), &repo, user.id) {
        let mut updated = (*repo).clone();
        updated.collaborators.push(Collaborator {
            user_id: user.id,
            role: asked.unwrap_or(RepoRole::Write),
        });
        let tx = ctx.tx_mut()?;
        invitations::withdraw(tx, repo.id, user.id);
        tx.table_mut::<Repos>().replace(updated)?;
        return Ok(Reply::empty());
    }
    let now = ctx.now();
    let invitation = invitations::invite(ctx.tx_mut()?, repo.id, user.id, by.id, asked, now)?;
    let rendered: Value = render(ctx.tx(), ctx.urls(), &invitation, now)?;
    Ok(Reply::json(&rendered)?.status(StatusCode::CREATED))
}

fn remove(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let user = person(ctx.tx(), ctx.param("username")?)?.clone();
    let by = sender(ctx)?;
    let tx = ctx.tx_mut()?;
    if direct_role(&repo, user.id).is_some() {
        invitations::cancel_sent_by(tx, repo.id, user.id);
        invitations::withdraw(tx, repo.id, user.id);
        grant(tx, &repo, &user, None, by.id)?;
    }
    Ok(Reply::empty())
}
