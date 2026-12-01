use std::sync::Arc;

use http::header::LINK;
use hubdouble_auth::repo_role;
use hubdouble_model::{AccountKind, ApiError, Environment, Repo, Team, Visibility};
use hubdouble_rest::{Ctx, Page, Reply};
use hubdouble_store::{Accounts, Deleted, Environments, Teams, Tx};
use serde::Deserialize;
use serde_json::json;

use crate::deployments::ensure_environment;
use crate::rows::{BranchPolicy, Protection, Protections, RequiredReviewers, Reviewer, WaitTimer};
use crate::view::View;

const MAX_WAIT_MINUTES: i64 = 43_200;
const MAX_REVIEWERS: usize = 6;

fn found(ctx: &Ctx<'_>) -> Result<Arc<Environment>, ApiError> {
    ctx.tx()
        .table::<Environments>()
        .by_name(ctx.repo()?.id, ctx.param("environment_name")?)
        .cloned()
        .ok_or_else(ApiError::not_found)
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let mut rows: Vec<&Arc<Environment>> =
        ctx.tx().table::<Environments>().in_repo(repo.id).collect();
    rows.sort_by_cached_key(|e| e.name.to_lowercase());
    let Page { page, per_page } = ctx.page_params()?;
    let start = (page - 1).saturating_mul(per_page).min(rows.len());
    let end = start.saturating_add(per_page).min(rows.len());
    let view = View::new(ctx.tx(), ctx.urls(), repo)?;
    let shown: Vec<_> = rows[start..end]
        .iter()
        .map(|e| view.environment(e))
        .collect();
    let reply = Reply::json(&json!({"total_count": rows.len(), "environments": shown}))?;
    match ctx.link_header(page, rows.len().div_ceil(per_page).max(1)) {
        Some(link) => reply.header(LINK, &link),
        None => Ok(reply),
    }
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let environment = found(ctx)?;
    let view = View::new(ctx.tx(), ctx.urls(), ctx.repo()?)?;
    Reply::json(&view.environment(&environment))
}

#[derive(Deserialize)]
struct ReviewerBody {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<i64>,
}

#[derive(Deserialize)]
struct PolicyBody {
    protected_branches: bool,
    custom_branch_policies: bool,
}

#[derive(Deserialize, Default)]
struct Body {
    wait_timer: Option<i64>,
    prevent_self_review: Option<bool>,
    reviewers: Option<Vec<ReviewerBody>>,
    deployment_branch_policy: Option<PolicyBody>,
}

const MAX_TEAM_DEPTH: usize = 64;

fn team_reads(tx: &Tx, team: &Team, repo: &Repo) -> bool {
    let teams = tx.table::<Teams>();
    let mut current = Some(team);
    for _ in 0..MAX_TEAM_DEPTH {
        let Some(team) = current else { break };
        if team.repos.iter().any(|r| r.repo_id == repo.id) {
            return true;
        }
        current = team.parent_id.and_then(|p| teams.get(p)).map(|p| &**p);
    }
    false
}

fn reviewer(tx: &Tx, repo: &Repo, body: &ReviewerBody) -> Result<Reviewer, ApiError> {
    let unknown = || ApiError::unprocessable("Invalid reviewer");
    let id = body.id.ok_or_else(unknown)?;
    match body.kind.as_deref() {
        Some("User") => tx
            .table::<Accounts>()
            .get(id)
            .filter(|a| a.kind != AccountKind::Organization)
            .filter(|a| {
                repo.visibility == Visibility::Public || repo_role(tx, a.id, repo).is_some()
            })
            .map(|a| Reviewer::User(a.id))
            .ok_or_else(unknown),
        Some("Team") => tx
            .table::<Teams>()
            .get(id)
            .filter(|t| t.org_id == repo.owner_id)
            .filter(|t| repo.visibility == Visibility::Public || team_reads(tx, t, repo))
            .map(|t| Reviewer::Team(t.id))
            .ok_or_else(unknown),
        _ => Err(unknown()),
    }
}

fn reviewers(tx: &Tx, repo: &Repo, body: &Body) -> Result<Vec<Reviewer>, ApiError> {
    let listed = body.reviewers.as_deref().unwrap_or_default();
    if listed.len() > MAX_REVIEWERS {
        return Err(ApiError::unprocessable(
            "An environment can have at most 6 reviewers",
        ));
    }
    let mut reviewers = Vec::with_capacity(listed.len());
    for entry in listed {
        let reviewer = reviewer(tx, repo, entry)?;
        if !reviewers.contains(&reviewer) {
            reviewers.push(reviewer);
        }
    }
    Ok(reviewers)
}

pub(crate) fn put(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let body = ctx.body::<Option<Body>>()?.unwrap_or_default();
    let repo = ctx.repo()?.clone();
    let name = ctx.param("environment_name")?.to_owned();
    if body
        .wait_timer
        .is_some_and(|m| !(0..=MAX_WAIT_MINUTES).contains(&m))
    {
        return Err(ApiError::unprocessable(
            "wait_timer must be between 0 and 43200 minutes",
        ));
    }
    if body
        .deployment_branch_policy
        .as_ref()
        .is_some_and(|p| p.protected_branches == p.custom_branch_policies)
    {
        return Err(ApiError::unprocessable(
            "protected_branches and custom_branch_policies cannot have the same value",
        ));
    }
    let reviewers = reviewers(ctx.tx(), &repo, &body)?;
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let environment = ensure_environment(tx, repo.id, &name, now)?;
    let before = tx.table::<Protections>().get(environment.id).cloned();
    let before = before.as_deref();
    let mut rule_id = |held: Option<i64>| held.unwrap_or_else(|| tx.next_id());
    let wait_timer = body.wait_timer.filter(|m| *m > 0).map(|minutes| WaitTimer {
        rule_id: rule_id(before.and_then(|p| p.wait_timer).map(|t| t.rule_id)),
        minutes,
    });
    let required = (!reviewers.is_empty()).then(|| RequiredReviewers {
        rule_id: rule_id(before.and_then(|p| p.reviewers.as_ref()).map(|r| r.rule_id)),
        prevent_self_review: body.prevent_self_review.unwrap_or(false),
        reviewers,
    });
    let branch_policy = body.deployment_branch_policy.map(|policy| BranchPolicy {
        rule_id: rule_id(before.and_then(|p| p.branch_policy).map(|b| b.rule_id)),
        protected_branches: policy.protected_branches,
        custom_branch_policies: policy.custom_branch_policies,
    });
    tx.table_mut::<Protections>().replace(Protection {
        environment_id: environment.id,
        repo_id: repo.id,
        can_admins_bypass: before.is_none_or(|p| p.can_admins_bypass),
        wait_timer,
        reviewers: required,
        branch_policy,
    })?;
    let environment = Environment {
        updated_at: now,
        ..Environment::clone(&environment)
    };
    tx.table_mut::<Environments>()
        .replace(environment.clone())?;
    let view = View::new(ctx.tx(), ctx.urls(), &repo)?;
    Reply::json(&view.environment(&environment))
}

pub(crate) fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let environment = found(ctx)?;
    ctx.tx_mut()?.delete(&Deleted::Environment(environment))?;
    Ok(Reply::empty())
}
