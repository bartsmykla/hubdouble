use std::sync::Arc;

use hubdouble_admin::{Registrar, SeedCtx, ruleset_repository};
use hubdouble_api_gitdata::branch_rules::fork_root;
use hubdouble_auth::{Actor, Target, authorize, ruleset_bypass};
use hubdouble_model::{
    AccountKind, ApiError, BypassActor, Enforcement, Grant, Repo, Requirement, Rule, Ruleset,
    RulesetSource, RulesetTarget, Scope, node_id,
};
use hubdouble_render as render;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Repos, Rulesets, Tx};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::METADATA;

pub(crate) fn register(r: &mut Registrar<'_>) {
    r.rest
        .handle("repos/get-repo-ruleset", METADATA, get_ruleset);
    r.rest
        .handle("repos/get-branch-rules", METADATA, branch_rules);
    r.admin.kind("ruleset", ruleset_kind);
}

fn source_name(tx: &Tx, r: &Ruleset) -> Result<String, ApiError> {
    let accounts = tx.table::<Accounts>();
    let missing = || ApiError::internal("the ruleset's source is missing");
    match r.source_type {
        RulesetSource::Organization => {
            Ok(accounts.get(r.source_id).ok_or_else(missing)?.login.clone())
        }
        RulesetSource::Repository => {
            let repo = tx.table::<Repos>().get(r.source_id).ok_or_else(missing)?;
            crate::full_name(tx, repo)
        }
    }
}

fn get_ruleset(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let tx = ctx.tx();
    let id = ctx.param_i64("ruleset_id")?;
    let parents = ctx.query().get("includes_parents") != Some("false");
    let r = tx
        .table::<Rulesets>()
        .get(id)
        .ok_or_else(ApiError::not_found)?;
    let bypass_repo = if r.target == RulesetTarget::Push {
        fork_root(tx, repo)
    } else {
        repo
    };
    let local = r.source_type == RulesetSource::Repository && r.repo_id == Some(repo.id);
    let reaches = |target: &Repo| {
        (r.target != RulesetTarget::Push || target.is_private())
            && r.governs(ruleset_repository(tx, target))
    };
    let inherited = || {
        reaches(repo)
            || (bypass_repo.id != repo.id
                && reads(tx, ctx.actor(), bypass_repo)
                && reaches(bypass_repo))
    };
    if !(local || (parents && inherited())) {
        return Err(ApiError::not_found());
    }
    let mut out = render::Ruleset::new(ctx.urls(), r, &source_name(tx, r)?);
    out.current_user_can_bypass = Some(ruleset_bypass(tx, ctx.actor(), bypass_repo, r).as_str());
    if !edits(tx, ctx.actor(), r) {
        out.bypass_actors = None;
    }
    Reply::json(&out)
}

const EDIT_REPO_RULESET: Requirement = Requirement {
    any_of: &[Grant::write("administration")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

const EDIT_ORG_RULESET: Requirement = Requirement {
    any_of: &[Grant::write("organization_administration")],
    all_of: &[],
    scope: Scope::Org,
    scopes: &[],
};

fn reads(tx: &Tx, actor: &Actor, repo: &Repo) -> bool {
    tx.table::<Repos>()
        .get(repo.id)
        .is_some_and(|repo| authorize(tx, actor, &METADATA, Target::Repo(repo)).is_ok())
}

fn edits(tx: &Tx, actor: &Actor, r: &Ruleset) -> bool {
    match r.source_type {
        RulesetSource::Repository => tx.table::<Repos>().get(r.source_id).is_some_and(|repo| {
            authorize(tx, actor, &EDIT_REPO_RULESET, Target::Repo(repo)).is_ok()
        }),
        RulesetSource::Organization => tx
            .table::<Accounts>()
            .get(r.source_id)
            .is_some_and(|org| authorize(tx, actor, &EDIT_ORG_RULESET, Target::Org(org)).is_ok()),
    }
}

#[derive(Serialize)]
struct DetailedRule<'a> {
    #[serde(rename = "type")]
    rule_type: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    parameters: Option<&'a Value>,
    ruleset_source_type: &'static str,
    ruleset_source: Arc<str>,
    ruleset_id: i64,
}

fn branch_rules(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let tx = ctx.tx();
    let branch = ctx.param("branch")?;
    let target = ruleset_repository(tx, repo);
    let root_repo = fork_root(tx, repo);
    let root = if root_repo.id == repo.id || reads(tx, ctx.actor(), root_repo) {
        ruleset_repository(tx, root_repo)
    } else {
        target
    };
    let mut rules: Vec<(&Rule, &Ruleset, Arc<str>)> = Vec::new();
    for r in tx.table::<Rulesets>().iter().filter(|r| {
        r.applies_to_branch(target, branch)
            || r.applies_to_repository(target)
            || r.applies_to_push(target, root)
    }) {
        let source: Arc<str> = source_name(tx, r)?.into();
        rules.extend(
            r.rules
                .iter()
                .map(|rule| (rule, r.as_ref(), source.clone())),
        );
    }
    ctx.page(&rules, |(rule, r, source)| DetailedRule {
        rule_type: &rule.rule_type,
        parameters: rule.parameters.as_ref(),
        ruleset_source_type: r.source_type.as_str(),
        ruleset_source: source.clone(),
        ruleset_id: r.id,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BypassSeed {
    #[serde(default)]
    actor_id: Option<i64>,
    actor_type: String,
    #[serde(default = "always")]
    bypass_mode: String,
}

fn always() -> String {
    "always".to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleSeed {
    #[serde(rename = "type")]
    rule_type: String,
    #[serde(default)]
    parameters: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesetSeed {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    org: Option<String>,
    name: String,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    enforcement: Option<String>,
    #[serde(default)]
    bypass_actors: Vec<BypassSeed>,
    #[serde(default)]
    conditions: Option<Value>,
    #[serde(default)]
    rules: Vec<RuleSeed>,
}

const BYPASS_TYPES: [&str; 5] = [
    "Integration",
    "OrganizationAdmin",
    "RepositoryRole",
    "Team",
    "DeployKey",
];
const BYPASS_MODES: [&str; 3] = ["always", "pull_request", "exempt"];

fn ruleset_kind(ctx: &mut SeedCtx<'_>, v: Value) -> Result<(), ApiError> {
    let s: RulesetSeed = crate::admin::decode(v)?;
    let (source_type, source_id, repo_id) = match (&s.repository, &s.org) {
        (Some(full), None) => {
            let repo = crate::admin::repo_by_full_name(&ctx.tx, full)?;
            (RulesetSource::Repository, repo.id, Some(repo.id))
        }
        (None, Some(login)) => {
            let org = ctx
                .tx
                .table::<Accounts>()
                .by_login(login)
                .filter(|a| a.kind == AccountKind::Organization)
                .ok_or_else(|| ApiError::unprocessable(format!("no organization {login}")))?;
            (RulesetSource::Organization, org.id, None)
        }
        _ => {
            return Err(ApiError::unprocessable(
                "a ruleset names exactly one of repository and org",
            ));
        }
    };
    let target = match s.target.as_deref() {
        None => RulesetTarget::Branch,
        Some(t) => RulesetTarget::from_rest(t).ok_or_else(|| {
            ApiError::unprocessable(format!("target {t} is not branch, tag, push or repository"))
        })?,
    };
    if target == RulesetTarget::Repository && source_type != RulesetSource::Organization {
        return Err(ApiError::unprocessable(
            "only an organization ruleset targets repositories",
        ));
    }
    let enforcement = match s.enforcement.as_deref() {
        None => Enforcement::Active,
        Some(e) => Enforcement::from_rest(e).ok_or_else(|| {
            ApiError::unprocessable(format!(
                "enforcement {e} is not disabled, active or evaluate"
            ))
        })?,
    };
    for b in &s.bypass_actors {
        if !BYPASS_TYPES.contains(&b.actor_type.as_str())
            || !BYPASS_MODES.contains(&b.bypass_mode.as_str())
        {
            return Err(ApiError::unprocessable(format!(
                "bypass actor {} {} is not valid",
                b.actor_type, b.bypass_mode
            )));
        }
    }
    let id = s.id.unwrap_or_else(|| ctx.tx.next_id());
    let now = ctx.clock.now();
    ctx.tx.table_mut::<Rulesets>().insert(Ruleset {
        id,
        node_id: node_id::entity(node_id::RULESET, id),
        source_type,
        source_id,
        repo_id,
        name: s.name,
        target,
        enforcement,
        bypass_actors: s
            .bypass_actors
            .into_iter()
            .map(|b| BypassActor {
                actor_id: b.actor_id,
                actor_type: b.actor_type,
                bypass_mode: b.bypass_mode,
            })
            .collect(),
        conditions: s.conditions,
        rules: s
            .rules
            .into_iter()
            .map(|r| Rule {
                rule_type: r.rule_type,
                parameters: r.parameters,
            })
            .collect(),
        created_at: now,
        updated_at: now,
    })?;
    Ok(())
}
