use std::sync::Arc;

use http::StatusCode;
use hubdouble_auth::{Actor, installation_selects, repo_role};
use hubdouble_model::{Access, ApiError, App, Environment, FieldError, Repo, RepoRole};
use hubdouble_render::Urls;
use hubdouble_rest::{Ctx, Page, Reply};
use hubdouble_store::{Apps, Installations, Tx};
use serde::{Deserialize, Serialize};

use crate::branch_policies::{invalid, leading_id, linked, window};
use crate::deployments::{object_body, present};
use crate::environments::found;
use crate::rows::{CustomRule, CustomRules, rule_node_id};

const EVENT: &str = "deployment_protection_rule";
const MAX_RULES: usize = 6;
const RESOURCE: &str = "Gate";

#[derive(Serialize)]
struct AppView<'a> {
    id: i64,
    node_id: &'a str,
    slug: &'a str,
    integration_url: String,
}

#[derive(Serialize)]
struct RuleView<'a> {
    id: i64,
    node_id: String,
    app: AppView<'a>,
    enabled: bool,
}

#[derive(Serialize)]
struct Rules<'a> {
    total_count: usize,
    custom_deployment_protection_rules: Vec<RuleView<'a>>,
}

#[derive(Serialize)]
struct Integrations<'a> {
    total_count: usize,
    available_custom_deployment_protection_rule_integrations: Vec<AppView<'a>>,
}

fn app_view<'a>(urls: &Urls, app: &'a App) -> AppView<'a> {
    AppView {
        id: app.id,
        node_id: &app.node_id,
        slug: &app.slug,
        integration_url: format!("{}/apps/{}", urls.api, app.slug),
    }
}

fn available<'a>(tx: &'a Tx, repo: &'a Repo) -> Vec<(i64, &'a Arc<App>)> {
    let apps = tx.table::<Apps>();
    let mut apps: Vec<(i64, &Arc<App>)> = tx
        .table::<Installations>()
        .iter()
        .filter(|i| {
            installation_selects(i, repo)
                && i.suspended_at.is_none()
                && i.permissions.get("deployments") >= Some(&Access::Read)
        })
        .filter_map(|i| Some((i.id, apps.get(i.app_id)?)))
        .filter(|(_, app)| app.events.iter().any(|e| e == EVENT))
        .collect();
    apps.sort_unstable_by_key(|(_, a)| a.id);
    apps
}

fn enabled<'a>(
    tx: &'a Tx,
    repo: &'a Repo,
    environment: &Environment,
) -> Vec<(&'a Arc<CustomRule>, &'a Arc<App>)> {
    let installations = tx.table::<Installations>();
    let apps = tx.table::<Apps>();
    tx.table::<CustomRules>()
        .in_repo(repo.id)
        .filter(|rule| rule.environment_id == environment.id)
        .filter_map(|rule| {
            installations
                .get(rule.installation_id)
                .filter(|i| i.app_id == rule.app_id && installation_selects(i, repo))?;
            Some((rule, apps.get(rule.app_id)?))
        })
        .collect()
}

fn rule_view<'a>(urls: &Urls, rule: &CustomRule, app: &'a App) -> RuleView<'a> {
    RuleView {
        id: rule.id,
        node_id: rule_node_id(rule.repo_id, rule.id),
        app: app_view(urls, app),
        enabled: true,
    }
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let environment = found(ctx)?;
    let rules = enabled(ctx.tx(), ctx.repo()?, &environment);
    let reply = Reply::json(&Rules {
        total_count: rules.len(),
        custom_deployment_protection_rules: rules
            .iter()
            .map(|(rule, app)| rule_view(ctx.urls(), rule, app))
            .collect(),
    })?;
    let asked = ctx.page_params().unwrap_or_else(|_| Page {
        page: usize::MAX,
        per_page: ctx.per_page(),
    });
    linked(ctx, asked, rules.len(), reply)
}

fn administers(ctx: &Ctx<'_>) -> Result<(), ApiError> {
    let Actor::User { user, .. } = ctx.actor() else {
        return Ok(());
    };
    if repo_role(ctx.tx(), user.id, ctx.repo()?) == Some(RepoRole::Admin) {
        Ok(())
    } else {
        Err(ApiError::forbidden("Must have admin rights to Repository."))
    }
}

pub(crate) fn integrations(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    administers(ctx)?;
    let environment = found(ctx)?;
    let repo = ctx.repo()?;
    let protecting: Vec<i64> = enabled(ctx.tx(), repo, &environment)
        .iter()
        .map(|(_, app)| app.id)
        .collect();
    let apps: Vec<&Arc<App>> = available(ctx.tx(), repo)
        .into_iter()
        .map(|(_, app)| app)
        .filter(|app| !protecting.contains(&app.id))
        .collect();
    let (page, shown) = window(ctx, apps.len())?;
    let reply = Reply::json(&Integrations {
        total_count: apps.len(),
        available_custom_deployment_protection_rule_integrations: apps[shown]
            .iter()
            .map(|app| app_view(ctx.urls(), app))
            .collect(),
    })?;
    linked(ctx, page, apps.len(), reply)
}

fn rule(ctx: &Ctx<'_>, environment: &Environment) -> Result<(CustomRule, Arc<App>), ApiError> {
    let id = leading_id(ctx.param("protection_rule_id")?)?;
    enabled(ctx.tx(), ctx.repo()?, environment)
        .into_iter()
        .find(|(rule, _)| rule.id == id)
        .map(|(rule, app)| (**rule, app.clone()))
        .ok_or_else(ApiError::not_found)
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let environment = found(ctx)?;
    let (rule, app) = rule(ctx, &environment)?;
    Reply::json(&rule_view(ctx.urls(), &rule, &app))
}

#[derive(Deserialize)]
struct Body {
    #[serde(default, deserialize_with = "present")]
    integration_id: Option<i64>,
}

pub(crate) fn create(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let environment = found(ctx)?;
    object_body(ctx)?;
    let body: Body = ctx.body()?;
    let integration = body
        .integration_id
        .ok_or_else(|| invalid(RESOURCE, "integration_id", "missing_field"))?;
    let repo = ctx.repo()?.clone();
    let (installation_id, app) = available(ctx.tx(), &repo)
        .into_iter()
        .find(|(_, a)| a.id == integration)
        .map(|(installation, app)| (installation, app.clone()))
        .ok_or_else(|| invalid(RESOURCE, "integration_id", "invalid"))?;
    let kept: Vec<i64> = enabled(ctx.tx(), &repo, &environment)
        .iter()
        .map(|(rule, _)| rule.id)
        .collect();
    let tx = ctx.tx_mut()?;
    tx.table_mut::<CustomRules>()
        .remove_where(|r| r.environment_id == environment.id && !kept.contains(&r.id));
    let held = tx.table::<CustomRules>();
    if held
        .in_repo(repo.id)
        .any(|r| r.environment_id == environment.id && r.app_id == integration)
    {
        return Err(invalid(RESOURCE, "integration_id", "already_exists"));
    }
    if kept.len() >= MAX_RULES {
        return Err(
            ApiError::unprocessable("Validation Failed").with_error(FieldError {
                resource: RESOURCE.to_owned(),
                field: "base".to_owned(),
                code: "custom".to_owned(),
                message: Some(
                    "A maximum of 6 deployment protection rules can be enabled on an environment"
                        .to_owned(),
                ),
                value: None,
            }),
        );
    }
    let id = tx.next_id();
    let created = tx.table_mut::<CustomRules>().insert(CustomRule {
        id,
        repo_id: repo.id,
        environment_id: environment.id,
        app_id: app.id,
        installation_id,
    })?;
    Ok(Reply::json(&rule_view(ctx.urls(), &created, &app))?.status(StatusCode::CREATED))
}

pub(crate) fn disable(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let environment = found(ctx)?;
    let (rule, _) = rule(ctx, &environment)?;
    ctx.tx_mut()?.table_mut::<CustomRules>().remove(rule.id);
    Ok(Reply::empty())
}
