use hubdouble_model::{ApiError, Environment, Repo, Timestamp};
use hubdouble_render::{Integration, SimpleUser, Team, Urls, escape, query_escape};
use hubdouble_store::{Accounts, Apps, Repos, Teams, Tx};
use serde::Serialize;
use serde_json::{Value, json};

use crate::rows::{
    Deployment, DeploymentStatus, PROTECTION_RULE, Protection, Protections, Reviewer,
};

#[derive(Serialize)]
pub(crate) struct DeploymentView<'a> {
    pub(crate) url: String,
    id: i64,
    node_id: &'a str,
    task: &'a str,
    original_environment: &'a str,
    environment: &'a str,
    description: Option<&'a str>,
    created_at: Timestamp,
    updated_at: Timestamp,
    statuses_url: String,
    repository_url: &'a str,
    creator: SimpleUser,
    sha: &'a str,
    #[serde(rename = "ref")]
    reference: &'a str,
    payload: &'a Value,
    transient_environment: bool,
    production_environment: bool,
    performed_via_github_app: Option<Integration>,
}

#[derive(Serialize)]
pub(crate) struct StatusView<'a> {
    pub(crate) url: String,
    id: i64,
    node_id: &'a str,
    state: &'static str,
    creator: SimpleUser,
    description: &'a str,
    environment: &'a str,
    target_url: &'a str,
    created_at: Timestamp,
    updated_at: Timestamp,
    deployment_url: String,
    repository_url: &'a str,
    environment_url: &'a str,
    log_url: &'a str,
    performed_via_github_app: Option<Integration>,
}

#[derive(Serialize)]
struct BranchPolicyView {
    protected_branches: bool,
    custom_branch_policies: bool,
}

#[derive(Serialize)]
pub(crate) struct EnvironmentView<'a> {
    id: i64,
    node_id: &'a str,
    name: &'a str,
    url: String,
    html_url: String,
    created_at: Timestamp,
    updated_at: Timestamp,
    can_admins_bypass: bool,
    protection_rules: Vec<Value>,
    deployment_branch_policy: Option<BranchPolicyView>,
}

pub(crate) struct View<'a> {
    tx: &'a Tx,
    urls: &'a Urls,
    api: String,
    web: String,
}

fn rule(id: i64, kind: &str) -> Value {
    json!({
        "id": id,
        "node_id": hubdouble_model::node_id::entity(PROTECTION_RULE, id),
        "type": kind,
    })
}

impl<'a> View<'a> {
    pub(crate) fn new(tx: &'a Tx, urls: &'a Urls, repo: &Repo) -> Result<View<'a>, ApiError> {
        let owner = tx
            .table::<Accounts>()
            .get(repo.owner_id)
            .ok_or_else(ApiError::not_found)?;
        let name = format!("{}/{}", escape(&owner.login), escape(&repo.name));
        Ok(View {
            tx,
            urls,
            api: format!("{}/repos/{name}", urls.api),
            web: format!("{}/{name}", urls.web),
        })
    }

    pub(crate) fn of(tx: &'a Tx, urls: &'a Urls, repo: i64) -> Result<View<'a>, ApiError> {
        let repo = tx
            .table::<Repos>()
            .get(repo)
            .ok_or_else(ApiError::not_found)?;
        View::new(tx, urls, repo)
    }

    fn user(&self, id: i64) -> SimpleUser {
        SimpleUser::new(self.urls, self.tx.table::<Accounts>().author(id))
    }

    fn app(&self, id: Option<i64>) -> Option<Integration> {
        let app = self.tx.table::<Apps>().get(id?)?;
        let owner = self.tx.table::<Accounts>().get(app.owner_id)?;
        Some(Integration::new(self.urls, app, owner))
    }

    fn deployment_url(&self, id: i64) -> String {
        format!("{}/deployments/{id}", self.api)
    }

    pub(crate) fn deployment<'d>(&'d self, d: &'d Deployment) -> DeploymentView<'d> {
        let url = self.deployment_url(d.id);
        DeploymentView {
            statuses_url: format!("{url}/statuses"),
            url,
            id: d.id,
            node_id: &d.node_id,
            task: &d.task,
            original_environment: &d.original_environment,
            environment: &d.environment,
            description: d.description.as_deref(),
            created_at: d.created_at,
            updated_at: d.updated_at,
            repository_url: &self.api,
            creator: self.user(d.creator_id),
            sha: &d.sha,
            reference: &d.reference,
            payload: &d.payload,
            transient_environment: d.transient_environment,
            production_environment: d.production_environment,
            performed_via_github_app: self.app(d.app_id),
        }
    }

    pub(crate) fn status<'d>(&'d self, s: &'d DeploymentStatus) -> StatusView<'d> {
        let deployment_url = self.deployment_url(s.deployment_id);
        StatusView {
            url: format!("{deployment_url}/statuses/{}", s.id),
            id: s.id,
            node_id: &s.node_id,
            state: s.state.as_str(),
            creator: self.user(s.creator_id),
            description: &s.description,
            environment: &s.environment,
            target_url: &s.target_url,
            created_at: s.created_at,
            updated_at: s.created_at,
            deployment_url,
            repository_url: &self.api,
            environment_url: &s.environment_url,
            log_url: &s.log_url,
            performed_via_github_app: self.app(s.app_id),
        }
    }

    fn reviewer(&self, reviewer: Reviewer) -> Option<Value> {
        match reviewer {
            Reviewer::User(id) => {
                let account = self.tx.table::<Accounts>().get(id)?;
                Some(json!({"type": "User", "reviewer": SimpleUser::new(self.urls, account)}))
            }
            Reviewer::Team(id) => {
                let teams = self.tx.table::<Teams>();
                let team = teams.get(id)?;
                let org = self.tx.table::<Accounts>().get(team.org_id)?;
                let parent = team.parent_id.and_then(|p| teams.get(p));
                let team = Team::new(self.urls, team, org, parent.map(|p| &**p));
                Some(json!({"type": "Team", "reviewer": team}))
            }
        }
    }

    fn rules(&self, protection: &Protection) -> Vec<Value> {
        let mut rules = Vec::new();
        if let Some(timer) = protection.wait_timer {
            let mut value = rule(timer.rule_id, "wait_timer");
            value["wait_timer"] = json!(timer.minutes);
            rules.push((timer.rule_id, value));
        }
        if let Some(required) = &protection.reviewers {
            let mut value = rule(required.rule_id, "required_reviewers");
            value["prevent_self_review"] = json!(required.prevent_self_review);
            value["reviewers"] = required
                .reviewers
                .iter()
                .filter_map(|r| self.reviewer(*r))
                .collect();
            rules.push((required.rule_id, value));
        }
        if let Some(policy) = protection.branch_policy {
            rules.push((policy.rule_id, rule(policy.rule_id, "branch_policy")));
        }
        rules.sort_unstable_by_key(|(id, _)| *id);
        rules.into_iter().map(|(_, value)| value).collect()
    }

    pub(crate) fn environment<'d>(&'d self, e: &'d Environment) -> EnvironmentView<'d> {
        let protection = self.tx.table::<Protections>().get(e.id);
        EnvironmentView {
            id: e.id,
            node_id: &e.node_id,
            name: &e.name,
            url: format!("{}/environments/{}", self.api, escape(&e.name)),
            html_url: format!(
                "{}/deployments/activity_log?environments_filter={}",
                self.web,
                query_escape(&e.name)
            ),
            created_at: e.created_at,
            updated_at: e.updated_at,
            can_admins_bypass: protection.is_none_or(|p| p.can_admins_bypass),
            protection_rules: protection.map_or_default(|p| self.rules(p)),
            deployment_branch_policy: protection.and_then(|p| p.branch_policy).map(|p| {
                BranchPolicyView {
                    protected_branches: p.protected_branches,
                    custom_branch_policies: p.custom_branch_policies,
                }
            }),
        }
    }
}

/// A rendered object in its webhook form: an App there has no `client_id`, and a status
/// without a log has no `log_url`.
pub(crate) fn webhook_form(value: &impl Serialize) -> Result<Value, ApiError> {
    let mut value = serde_json::to_value(value).map_err(|e| ApiError::internal(e.to_string()))?;
    if let Some(app) = value
        .get_mut("performed_via_github_app")
        .and_then(Value::as_object_mut)
    {
        app.remove("client_id");
    }
    if value.get("log_url").is_some_and(|url| url == "")
        && let Some(status) = value.as_object_mut()
    {
        status.remove("log_url");
    }
    Ok(value)
}
