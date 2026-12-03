use std::sync::Arc;

use hubdouble_ext::{ExtError, ExtSeedCtx, SeedEntry};
use hubdouble_model::{ApiError, Timestamp};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::AikidoError;
use crate::model::{
    AdminIssueGroupView, AdminIssueView, AdminRepoView, CodeRepo, Issue, IssueGroup, IssuedToken,
    LifecycleStatus, OAuthClient, default_severity_score,
};
use crate::state::AikidoState;

pub(crate) const SEED_KINDS: [&str; 4] = [
    "aikido_oauth_client",
    "aikido_code_repo",
    "aikido_issue_group",
    "aikido_issue",
];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedTokenInput {
    token: String,
    #[serde(default)]
    expires_at: Option<Timestamp>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OAuthClientInput {
    pub client_id: String,
    pub client_secret: String,
    #[serde(default)]
    pub token_ttl_seconds: Option<i64>,
    #[serde(default)]
    tokens: Vec<SeedTokenInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CodeRepoInput {
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub github_repo: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub active: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IssueGroupInput {
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub code_repo_id: Option<i64>,
    #[serde(default)]
    pub code_repo: Option<String>,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    pub severity: String,
    #[serde(default)]
    pub severity_score: Option<f64>,
    #[serde(default)]
    pub group_status: Option<String>,
    #[serde(default)]
    pub status: Option<LifecycleStatus>,
    #[serde(default)]
    pub how_to_fix: Option<String>,
    #[serde(default)]
    pub related_cve_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IssueInput {
    #[serde(default)]
    pub id: Option<i64>,
    pub group_id: i64,
    #[serde(default)]
    pub code_repo_id: Option<i64>,
    #[serde(default)]
    pub code_repo_branch_name: Option<String>,
    #[serde(default)]
    pub status: Option<LifecycleStatus>,
    #[serde(default)]
    pub affected_file: Option<String>,
    #[serde(default)]
    pub affected_package: Option<String>,
    #[serde(default)]
    pub start_line: Option<i64>,
    #[serde(default)]
    pub cve_id: Option<String>,
    #[serde(default)]
    pub installed_version: Option<String>,
    #[serde(default)]
    pub patched_versions: Vec<String>,
    #[serde(default)]
    pub exploitability: Option<String>,
}

fn seed_at(position: usize, kind: &str, err: ApiError) -> ExtError {
    let mut e = err;
    e.message = format!("seed entry {position} ({kind}): {}", e.message);
    ExtError::seed(e)
}

fn check_explicit_id(id: i64) -> Result<i64, AikidoError> {
    if id < 1 {
        return Err(AikidoError::Invalid(format!(
            "id {id} must be a positive integer"
        )));
    }
    if id == i64::MAX {
        return Err(AikidoError::Invalid(format!(
            "id {id} leaves no ID for subsequent objects"
        )));
    }
    Ok(id)
}

pub(crate) fn build_seeded_state(
    entries: Vec<SeedEntry>,
    ctx: &ExtSeedCtx<'_>,
    default_ttl: i64,
    env_client: Option<&OAuthClient>,
) -> Result<AikidoState, ExtError> {
    let mut state = AikidoState::default();
    let mut env_client_id = env_client.map(|c| c.client_id.as_str());
    if let Some(client) = env_client {
        state.insert_client(client.clone())?;
    }

    for entry in &entries {
        if let Some(raw_id) = entry.body.get("id").and_then(Value::as_i64) {
            let id = check_explicit_id(raw_id)
                .map_err(|e| seed_at(entry.position, entry.kind, e.into()))?;
            match entry.kind {
                "aikido_code_repo" => state.repo_seq = state.repo_seq.max(id),
                "aikido_issue_group" => state.group_seq = state.group_seq.max(id),
                "aikido_issue" => state.issue_seq = state.issue_seq.max(id),
                _ => {}
            }
        }
    }

    for entry in entries {
        let pos = entry.position;
        let kind = entry.kind;
        let apply = match kind {
            "aikido_oauth_client" => {
                apply_oauth_client(&mut state, entry.body, ctx, default_ttl, &mut env_client_id)
                    .map(|_| ())
            }
            "aikido_code_repo" => apply_code_repo(&mut state, entry.body, ctx).map(|_| ()),
            "aikido_issue_group" => apply_issue_group(&mut state, entry.body).map(|_| ()),
            "aikido_issue" => apply_issue(&mut state, entry.body).map(|_| ()),
            _ => Err(AikidoError::Invalid(format!(
                "unknown aikido seed kind {kind}"
            ))),
        };
        apply.map_err(|e| seed_at(pos, kind, e.into()))?;
    }

    Ok(state)
}

pub(crate) fn apply_admin_kind(
    state: &mut AikidoState,
    kind: &str,
    body: Value,
    ctx: &ExtSeedCtx<'_>,
    default_ttl: i64,
) -> Result<Value, AikidoError> {
    match kind {
        "aikido_oauth_client" => {
            let mut none = None;
            apply_oauth_client(state, body, ctx, default_ttl, &mut none)
        }
        "aikido_code_repo" => {
            let repo = apply_code_repo(state, body, ctx)?;
            serde_json::to_value(AdminRepoView::from(repo.as_ref()))
                .map_err(|e| AikidoError::Invalid(e.to_string()))
        }
        "aikido_issue_group" => {
            let group = apply_issue_group(state, body)?;
            serde_json::to_value(AdminIssueGroupView::from(group.as_ref()))
                .map_err(|e| AikidoError::Invalid(e.to_string()))
        }
        "aikido_issue" => {
            let issue = apply_issue(state, body)?;
            serde_json::to_value(AdminIssueView::from(issue.as_ref()))
                .map_err(|e| AikidoError::Invalid(e.to_string()))
        }
        _ => Err(AikidoError::Invalid(format!("unknown aikido kind {kind}"))),
    }
}

fn apply_oauth_client(
    state: &mut AikidoState,
    body: Value,
    ctx: &ExtSeedCtx<'_>,
    default_ttl: i64,
    overridable_env_client: &mut Option<&str>,
) -> Result<Value, AikidoError> {
    let input: OAuthClientInput =
        serde_json::from_value(body).map_err(|e| AikidoError::Invalid(e.to_string()))?;
    if input.client_id.trim().is_empty() {
        return Err(AikidoError::Invalid(
            "client_id must not be empty".to_owned(),
        ));
    }
    if input.client_secret.is_empty() {
        return Err(AikidoError::Invalid(
            "client_secret must not be empty".to_owned(),
        ));
    }
    let ttl = input.token_ttl_seconds.unwrap_or(default_ttl);
    if ttl <= 0 {
        return Err(AikidoError::Invalid(
            "token_ttl_seconds must be positive".to_owned(),
        ));
    }
    let client = OAuthClient {
        client_id: input.client_id.clone(),
        client_secret: input.client_secret,
        token_ttl_seconds: ttl,
    };
    if *overridable_env_client == Some(client.client_id.as_str()) {
        *overridable_env_client = None;
        state
            .clients
            .insert(client.client_id.clone(), Arc::new(client));
    } else {
        state.insert_client(client)?;
    }
    let now = ctx.clock.now();
    for tok in input.tokens {
        if tok.token.trim().is_empty() {
            return Err(AikidoError::Invalid("token must not be empty".to_owned()));
        }
        state.insert_token(IssuedToken {
            token: tok.token,
            client_id: input.client_id.clone(),
            issued_at: now,
            expires_at: tok.expires_at,
            revoked: false,
            owner_seeded: true,
        })?;
    }
    Ok(json!({ "client_id": input.client_id }))
}

pub(crate) fn apply_code_repo(
    state: &mut AikidoState,
    body: Value,
    ctx: &ExtSeedCtx<'_>,
) -> Result<Arc<CodeRepo>, AikidoError> {
    let input: CodeRepoInput =
        serde_json::from_value(body).map_err(|e| AikidoError::Invalid(e.to_string()))?;
    let id = match input.id {
        Some(given) => check_explicit_id(given)?,
        None => state.next_repo_id()?,
    };
    let gh = match input.github_repo.as_deref() {
        Some(full) => {
            let (owner, name) = full.split_once('/').ok_or_else(|| {
                AikidoError::Invalid(format!("github_repo {full:?} must be owner/name"))
            })?;
            let found = ctx.github.repo_by_full_name(owner, name).ok_or_else(|| {
                AikidoError::Invalid(format!("no GitHub repository {full} is seeded"))
            })?;
            Some(found)
        }
        None => None,
    };
    let name = input
        .name
        .or_else(|| gh.as_ref().map(|r| r.name.clone()))
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            AikidoError::Invalid("name is required when github_repo is absent".to_owned())
        })?;
    let project = input
        .project
        .or_else(|| gh.as_ref().map(|r| r.owner.clone()))
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            AikidoError::Invalid("project is required when github_repo is absent".to_owned())
        })?;
    let provider = input.provider.unwrap_or_else(|| "github".to_owned());
    let url = input
        .url
        .or_else(|| gh.as_ref().map(|r| r.web_url.clone()))
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            AikidoError::Invalid("url is required when github_repo is absent".to_owned())
        })?;
    let branch = input
        .branch
        .or_else(|| gh.as_ref().map(|r| r.default_branch.clone()))
        .unwrap_or_else(|| "main".to_owned());
    state.insert_repo(CodeRepo {
        id,
        name,
        project,
        provider,
        url,
        branch,
        active: input.active.unwrap_or(true),
    })
}

pub(crate) fn apply_issue_group(
    state: &mut AikidoState,
    body: Value,
) -> Result<Arc<IssueGroup>, AikidoError> {
    let input: IssueGroupInput =
        serde_json::from_value(body).map_err(|e| AikidoError::Invalid(e.to_string()))?;
    let id = match input.id {
        Some(given) => check_explicit_id(given)?,
        None => state.next_group_id()?,
    };
    let code_repo_id = match (input.code_repo_id, input.code_repo.as_deref()) {
        (Some(repo_id), None) => repo_id,
        (None, Some(reference)) => state.resolve_repo_ref(reference)?,
        (Some(_), Some(_)) => {
            return Err(AikidoError::Invalid(
                "set either code_repo_id or code_repo, not both".to_owned(),
            ));
        }
        (None, None) => {
            return Err(AikidoError::Invalid(
                "code_repo_id or code_repo is required".to_owned(),
            ));
        }
    };
    if input.title.trim().is_empty() {
        return Err(AikidoError::Invalid("title must not be empty".to_owned()));
    }
    if input.kind.trim().is_empty() {
        return Err(AikidoError::Invalid("type must not be empty".to_owned()));
    }
    if input.severity.trim().is_empty() {
        return Err(AikidoError::Invalid(
            "severity must not be empty".to_owned(),
        ));
    }
    let severity_score = input
        .severity_score
        .unwrap_or_else(|| default_severity_score(&input.severity));
    if !severity_score.is_finite() {
        return Err(AikidoError::Invalid(
            "severity_score must be a finite number".to_owned(),
        ));
    }
    state.insert_group(IssueGroup {
        id,
        code_repo_id,
        title: input.title,
        description: input.description.unwrap_or_default(),
        kind: input.kind,
        severity: input.severity,
        severity_score,
        group_status: input.group_status.unwrap_or_else(|| "open".to_owned()),
        status: input.status.unwrap_or(LifecycleStatus::Open),
        how_to_fix: input.how_to_fix.unwrap_or_default(),
        related_cve_ids: input.related_cve_ids,
    })
}

pub(crate) fn apply_issue(state: &mut AikidoState, body: Value) -> Result<Arc<Issue>, AikidoError> {
    let input: IssueInput =
        serde_json::from_value(body).map_err(|e| AikidoError::Invalid(e.to_string()))?;
    let id = match input.id {
        Some(given) => check_explicit_id(given)?,
        None => state.next_issue_id()?,
    };
    let group = state.groups.get(&input.group_id).cloned().ok_or_else(|| {
        AikidoError::Invalid(format!("group_id {} does not exist", input.group_id))
    })?;
    let code_repo_id = input.code_repo_id.unwrap_or(group.code_repo_id);
    let repo = state.repos.get(&code_repo_id).cloned().ok_or_else(|| {
        AikidoError::Invalid(format!("code_repo_id {code_repo_id} does not exist"))
    })?;
    let branch = input
        .code_repo_branch_name
        .unwrap_or_else(|| repo.branch.clone());
    let status = input.status.unwrap_or(group.status);
    state.insert_issue(Issue {
        id,
        group_id: input.group_id,
        code_repo_id,
        code_repo_branch_name: branch,
        status,
        affected_file: input.affected_file,
        affected_package: input.affected_package,
        start_line: input.start_line,
        cve_id: input.cve_id,
        installed_version: input.installed_version,
        patched_versions: input.patched_versions,
        exploitability: input.exploitability,
    })
}
