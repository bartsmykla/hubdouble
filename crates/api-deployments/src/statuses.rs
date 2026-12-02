use std::sync::Arc;

use http::StatusCode;
use http::header::LOCATION;
use hubdouble_hooks::emit;
use hubdouble_model::{ApiError, Event, FieldError, Timestamp, node_id};
use hubdouble_render::Urls;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::TxMut;
use serde::Deserialize;
use serde_json::Map;

use crate::deployments::{
    Author, author, ensure_environment, found, object_body, present, same_name,
};
use crate::rows::{
    DEPLOYMENT_STATUS, Deployment, DeploymentStatus, DeploymentStatuses, Deployments, State, latest,
};
use crate::view::{View, webhook_form};

const MAX_DESCRIPTION: usize = 140;
const RETENTION_SECONDS: i64 = 90 * 24 * 60 * 60;

#[derive(Default)]
pub(crate) struct NewStatus {
    pub(crate) target_url: Option<String>,
    pub(crate) log_url: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) environment: Option<String>,
    pub(crate) environment_url: Option<String>,
    pub(crate) auto_inactive: Option<bool>,
}

fn store(
    tx: &mut TxMut<'_>,
    author: Author,
    deployment: &Deployment,
    state: State,
    new: NewStatus,
    (id, now): (Option<i64>, Timestamp),
) -> Result<Arc<DeploymentStatus>, ApiError> {
    let deployment = tx
        .table::<Deployments>()
        .get(deployment.id)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    let environment = new
        .environment
        .filter(|e| !e.is_empty())
        .or_else(|| {
            latest(tx.table::<DeploymentStatuses>(), deployment.id).map(|s| s.environment.clone())
        })
        .unwrap_or_else(|| deployment.environment.clone());
    ensure_environment(tx, deployment.repo_id, &environment, now)?;
    let log_url = new
        .log_url
        .filter(|url| !url.is_empty())
        .or(new.target_url)
        .unwrap_or_default();
    let id = id.unwrap_or_else(|| tx.next_id());
    let status = tx
        .table_mut::<DeploymentStatuses>()
        .insert(DeploymentStatus {
            id,
            node_id: node_id::entity(DEPLOYMENT_STATUS, id),
            repo_id: deployment.repo_id,
            deployment_id: deployment.id,
            state,
            creator_id: author.account,
            app_id: author.app,
            description: new.description.unwrap_or_default(),
            environment: environment.clone(),
            target_url: log_url.clone(),
            log_url,
            environment_url: new.environment_url.unwrap_or_default(),
            created_at: now,
        })?;
    tx.table_mut::<Deployments>().replace(Deployment {
        environment,
        updated_at: now,
        ..Deployment::clone(&deployment)
    })?;
    Ok(status)
}
fn replaced(tx: &TxMut<'_>, by: &Deployment, environment: &str) -> Vec<(Arc<Deployment>, String)> {
    let statuses = tx.table::<DeploymentStatuses>();
    tx.table::<Deployments>()
        .in_repo(by.repo_id)
        .filter(|d| {
            d.id < by.id && !d.transient_environment && same_name(&d.environment, environment)
        })
        .filter_map(|d| {
            latest(statuses, d.id)
                .filter(|s| s.state == State::Success)
                .map(|s| (d.clone(), s.log_url.clone()))
        })
        .collect()
}
fn invalid(field: &str, message: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "DeploymentStatus".to_owned(),
        field: field.to_owned(),
        code: "custom".to_owned(),
        message: Some(message.to_owned()),
        value: None,
    })
}

fn web_url(url: &str) -> bool {
    url.parse::<http::Uri>().is_ok_and(|u| {
        matches!(u.scheme_str(), Some("http" | "https")) && u.host().is_some_and(|h| !h.is_empty())
    })
}

pub(crate) fn insert(
    tx: &mut TxMut<'_>,
    author: Author,
    deployment: &Deployment,
    state: State,
    new: NewStatus,
    (id, now): (Option<i64>, Timestamp),
) -> Result<Arc<DeploymentStatus>, ApiError> {
    if new
        .description
        .as_ref()
        .is_some_and(|d| d.chars().count() > MAX_DESCRIPTION)
    {
        return Err(invalid(
            "description",
            "description is too long (maximum is 140 characters)",
        ));
    }
    for (field, url) in [
        ("target_url", &new.target_url),
        ("log_url", &new.log_url),
        ("environment_url", &new.environment_url),
    ] {
        if url.as_deref().is_some_and(|u| !u.is_empty() && !web_url(u)) {
            return Err(invalid(field, &format!("{field} must use http(s) scheme")));
        }
    }
    let auto_inactive = new.auto_inactive.unwrap_or(true);
    let status = store(tx, author, deployment, state, new, (id, now))?;
    if state == State::Success && auto_inactive {
        for (earlier, log_url) in replaced(tx, deployment, &status.environment) {
            let kept = NewStatus {
                log_url: Some(log_url),
                ..NewStatus::default()
            };
            store(tx, author, &earlier, State::Inactive, kept, (None, now))?;
        }
    }
    if state == State::Inactive {
        return Ok(status);
    }
    let deployment = tx
        .table::<Deployments>()
        .get(deployment.id)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    let urls = Urls::new(tx.config(), "");
    let payload = {
        let view = View::of(tx, &urls, deployment.repo_id)?;
        Map::from_iter([
            (
                "deployment_status".to_owned(),
                webhook_form(&view.status(&status))?,
            ),
            (
                "deployment".to_owned(),
                webhook_form(&view.deployment(&deployment))?,
            ),
        ])
    };
    emit(
        tx,
        Event {
            name: "deployment_status",
            action: Some("created"),
            repo_id: Some(deployment.repo_id),
            org_id: None,
            sender_id: author.account,
            app_id: None,
            installation_id: None,
            payload,
        },
    );
    Ok(status)
}

pub(crate) fn state(text: Option<&str>) -> Result<State, ApiError> {
    let Some(text) = text else {
        return Err(ApiError::unprocessable(
            "Invalid request.\n\n\"state\" wasn't supplied.",
        ));
    };
    State::parse(text).ok_or_else(|| {
        let names: Vec<String> = State::ALL
            .iter()
            .map(|s| format!("\"{}\"", s.as_str()))
            .collect();
        ApiError::unprocessable(format!(
            "Invalid request.\n\n{text} is not a member of [{}].",
            names.join(", ")
        ))
    })
}

#[derive(Deserialize)]
struct Body {
    #[serde(default, deserialize_with = "present")]
    state: Option<String>,
    #[serde(default, deserialize_with = "present")]
    target_url: Option<String>,
    #[serde(default, deserialize_with = "present")]
    log_url: Option<String>,
    #[serde(default, deserialize_with = "present")]
    description: Option<String>,
    #[serde(default, deserialize_with = "present")]
    environment: Option<String>,
    #[serde(default, deserialize_with = "present")]
    environment_url: Option<String>,
    #[serde(default, deserialize_with = "present")]
    auto_inactive: Option<bool>,
}

pub(crate) fn create(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let author = author(ctx)?;
    let deployment = found(ctx)?;
    object_body(ctx)?;
    let body: Body = ctx.body()?;
    let state = state(body.state.as_deref())?;
    let new = NewStatus {
        target_url: body.target_url,
        log_url: body.log_url,
        description: body.description,
        environment: body.environment,
        environment_url: body.environment_url,
        auto_inactive: body.auto_inactive,
    };
    let now = ctx.now();
    let status = insert(ctx.tx_mut()?, author, &deployment, state, new, (None, now))?;
    let view = View::new(ctx.tx(), ctx.urls(), ctx.repo()?)?;
    let rendered = view.status(&status);
    Reply::json(&rendered)?
        .status(StatusCode::CREATED)
        .header(LOCATION, &rendered.url)
}

fn retained(
    statuses: &DeploymentStatuses,
    deployment: i64,
    now: Timestamp,
) -> Vec<&Arc<DeploymentStatus>> {
    let oldest = now.0 - RETENTION_SECONDS;
    statuses
        .children(deployment)
        .rev()
        .enumerate()
        .filter(|(i, s)| *i == 0 || s.created_at.0 >= oldest)
        .map(|(_, s)| s)
        .collect()
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let deployment = found(ctx)?;
    let rows = retained(
        ctx.tx().table::<DeploymentStatuses>(),
        deployment.id,
        ctx.now(),
    );
    let view = View::new(ctx.tx(), ctx.urls(), ctx.repo()?)?;
    ctx.page(&rows, |s| view.status(s))
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let deployment = found(ctx)?;
    let status = ctx
        .tx()
        .table::<DeploymentStatuses>()
        .get(ctx.param_i64("status_id")?)
        .filter(|s| s.deployment_id == deployment.id)
        .filter(|s| {
            s.created_at.0 >= ctx.now().0 - RETENTION_SECONDS
                || latest(ctx.tx().table::<DeploymentStatuses>(), deployment.id)
                    .is_some_and(|newest| newest.id == s.id)
        })
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    let view = View::new(ctx.tx(), ctx.urls(), ctx.repo()?)?;
    Reply::json(&view.status(&status))
}
