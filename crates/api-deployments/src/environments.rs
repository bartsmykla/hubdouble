use std::sync::Arc;

use http::header::LINK;
use hubdouble_auth::repo_role;
use hubdouble_model::{AccountKind, ApiError, Environment, Repo, Team, Visibility};
use hubdouble_rest::{Ctx, Page, Reply};
use hubdouble_store::{Accounts, Deleted, Environments, Teams, Tx};
use serde::{Deserialize, Deserializer};
use serde_json::json;

use crate::deployments::{ensure_environment, object_body, present};
use crate::rows::{
    BranchPatterns, BranchPolicy, Protection, Protections, RequiredReviewers, Reviewer, WaitTimer,
};
use crate::view::View;

const MAX_WAIT_MINUTES: i64 = 43_200;
const MAX_REVIEWERS: usize = 6;

pub(crate) fn found(ctx: &Ctx<'_>) -> Result<Arc<Environment>, ApiError> {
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
#[serde(deny_unknown_fields)]
struct Body {
    #[serde(default, deserialize_with = "present")]
    wait_timer: Option<i64>,
    #[serde(default, deserialize_with = "present")]
    prevent_self_review: Option<bool>,
    #[serde(default)]
    reviewers: Member<Vec<ReviewerBody>>,
    #[serde(default)]
    deployment_branch_policy: Member<PolicyBody>,
    #[serde(default, deserialize_with = "present")]
    can_admins_bypass: Option<bool>,
}

#[derive(Default)]
enum Member<T> {
    #[default]
    Absent,
    Null,
    Given(T),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Member<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Member<T>, D::Error> {
        Option::<T>::deserialize(d).map(|given| given.map_or(Member::Null, Member::Given))
    }
}

const MAX_TEAM_DEPTH: usize = 32;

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
            .filter(|t| {
                team_reads(tx, t, repo)
                    || repo.visibility == Visibility::Public && t.org_id == repo.owner_id
            })
            .map(|t| Reviewer::Team(t.id))
            .ok_or_else(unknown),
        _ => Err(unknown()),
    }
}

fn reviewers(tx: &Tx, repo: &Repo, listed: &[ReviewerBody]) -> Result<Vec<Reviewer>, ApiError> {
    let mut reviewers = Vec::with_capacity(listed.len());
    for entry in listed {
        let reviewer = reviewer(tx, repo, entry)?;
        if !reviewers.contains(&reviewer) {
            reviewers.push(reviewer);
        }
    }
    if reviewers.len() > MAX_REVIEWERS {
        return Err(ApiError::unprocessable(
            "An environment can have at most 6 reviewers",
        ));
    }
    Ok(reviewers)
}

pub(crate) fn put(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    object_body(ctx)?;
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
    if let Member::Given(policy) = &body.deployment_branch_policy
        && policy.protected_branches == policy.custom_branch_policies
    {
        return Err(ApiError::unprocessable(
            "protected_branches and custom_branch_policies cannot have the same value",
        ));
    }
    let listed = match &body.reviewers {
        Member::Absent => None,
        Member::Null => Some(Vec::new()),
        Member::Given(list) => Some(reviewers(ctx.tx(), &repo, list)?),
    };
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let environment = ensure_environment(tx, repo.id, &name, now)?;
    let before = tx.table::<Protections>().get(environment.id).cloned();
    let before = before.as_deref();
    let held_timer = before.and_then(|p| p.wait_timer);
    let held_reviewers = before.and_then(|p| p.reviewers.as_ref());
    let held_policy = before.and_then(|p| p.branch_policy);
    let mut rule_id = |held: Option<i64>| held.unwrap_or_else(|| tx.next_id());
    let wait_timer = match body.wait_timer {
        None => held_timer,
        Some(0) => None,
        Some(minutes) => Some(WaitTimer {
            rule_id: rule_id(held_timer.map(|t| t.rule_id)),
            minutes,
        }),
    };
    let chosen = listed.or_else(|| held_reviewers.map(|r| r.reviewers.clone()));
    let required = chosen
        .filter(|reviewers| !reviewers.is_empty())
        .map(|reviewers| RequiredReviewers {
            rule_id: rule_id(held_reviewers.map(|r| r.rule_id)),
            prevent_self_review: body
                .prevent_self_review
                .or(held_reviewers.map(|r| r.prevent_self_review))
                .unwrap_or(false),
            reviewers,
        });
    let branch_policy = match body.deployment_branch_policy {
        Member::Absent => held_policy,
        Member::Null => None,
        Member::Given(policy) => Some(BranchPolicy {
            rule_id: rule_id(held_policy.map(|b| b.rule_id)),
            protected_branches: policy.protected_branches,
            custom_branch_policies: policy.custom_branch_policies,
        }),
    };
    if branch_policy.is_none() {
        tx.table_mut::<BranchPatterns>()
            .remove_children(environment.id);
    }
    tx.table_mut::<Protections>().replace(Protection {
        environment_id: environment.id,
        repo_id: repo.id,
        can_admins_bypass: body
            .can_admins_bypass
            .or(before.map(|p| p.can_admins_bypass))
            .unwrap_or(true),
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
