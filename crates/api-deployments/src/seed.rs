use std::sync::Arc;

use hubdouble_admin::{Admin, SeedCtx};
use hubdouble_model::{AccountKind, ApiError, Repo};
use hubdouble_store::{Accounts, Apps, Repos, Tx};
use serde::Deserialize;
use serde_json::Value;

use crate::deployments::{self, Author, NewDeployment, commit, no_ref, present};
use crate::rows::State;
use crate::statuses::{self, NewStatus};

pub(crate) fn register(admin: &mut Admin) {
    admin.kind("deployment", deployment);
}

fn repository(tx: &Tx, full_name: &str) -> Result<Arc<Repo>, ApiError> {
    let unknown = || ApiError::unprocessable("No such repository");
    let (owner, name) = full_name.split_once('/').ok_or_else(unknown)?;
    let owner = tx.table::<Accounts>().by_login(owner).ok_or_else(unknown)?;
    tx.table::<Repos>()
        .by_name(owner.id, name)
        .cloned()
        .ok_or_else(unknown)
}

fn author(tx: &Tx, login: &str, app: Option<&str>) -> Result<Author, ApiError> {
    let account = tx
        .table::<Accounts>()
        .by_login(login)
        .filter(|a| a.kind != AccountKind::Organization)
        .map(|a| a.id)
        .ok_or_else(|| ApiError::unprocessable("No such account"))?;
    let app = match app {
        Some(slug) => Some(
            tx.table::<Apps>()
                .by_slug(slug)
                .map(|a| a.id)
                .ok_or_else(|| ApiError::unprocessable("No such App"))?,
        ),
        None => None,
    };
    Ok(Author { account, app })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusSeed {
    state: String,
    creator: Option<String>,
    app: Option<String>,
    description: Option<String>,
    log_url: Option<String>,
    environment: Option<String>,
    environment_url: Option<String>,
    auto_inactive: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeploymentSeed {
    id: Option<i64>,
    repository: String,
    #[serde(rename = "ref")]
    reference: String,
    creator: String,
    app: Option<String>,
    task: Option<String>,
    environment: Option<String>,
    description: Option<String>,
    #[serde(default, deserialize_with = "present")]
    payload: Option<Value>,
    transient_environment: Option<bool>,
    production_environment: Option<bool>,
    #[serde(default)]
    statuses: Vec<StatusSeed>,
}

fn deployment(ctx: &mut SeedCtx<'_>, body: Value) -> Result<(), ApiError> {
    let seed: DeploymentSeed =
        serde_json::from_value(body).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    let repo = repository(&ctx.tx, &seed.repository)?;
    let creator = author(&ctx.tx, &seed.creator, seed.app.as_deref())?;
    let sha = commit(&ctx.tx, ctx.git, repo.id, &seed.reference)
        .ok_or_else(|| no_ref(&seed.reference))?
        .to_string();
    let now = ctx.clock.now();
    let new = NewDeployment {
        repo_id: repo.id,
        sha,
        reference: seed.reference,
        task: seed.task,
        payload: deployments::stored_payload(seed.payload)?,
        environment: seed.environment,
        description: seed.description,
        transient_environment: seed.transient_environment,
        production_environment: seed.production_environment,
    };
    let deployment = deployments::insert(&mut ctx.tx, creator, new, seed.id, now)?;
    for status in seed.statuses {
        let state = match status.state.as_str() {
            "waiting" => State::Waiting,
            other => statuses::state(Some(other))?,
        };
        let by = match (&status.creator, &status.app) {
            (None, None) => creator,
            (login, app) => author(
                &ctx.tx,
                login.as_deref().unwrap_or(&seed.creator),
                app.as_deref(),
            )?,
        };
        let new = NewStatus {
            target_url: None,
            log_url: status.log_url,
            description: status.description,
            environment: status.environment,
            environment_url: status.environment_url,
            auto_inactive: status.auto_inactive,
        };
        statuses::insert(&mut ctx.tx, by, &deployment, state, new, (None, now))?;
    }
    Ok(())
}
