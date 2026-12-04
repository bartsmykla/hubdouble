use std::sync::Arc;

use http::{Method, StatusCode};
use hubdouble_ext::{
    ExtAdminRequest, ExtAdminResponse, ExtSeedCtx, ExtStore, admin_empty_response,
    admin_error_response, admin_json_response, parse_json_body,
};
use hubdouble_model::ApiError;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

#[derive(Debug, Default)]
enum PatchField<T> {
    #[default]
    Unset,
    Clear,
    Set(T),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for PatchField<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match Option::<T>::deserialize(d)? {
            Some(v) => PatchField::Set(v),
            None => PatchField::Clear,
        })
    }
}

impl<T> PatchField<T> {
    fn apply(self, current: Option<T>) -> Option<T> {
        match self {
            PatchField::Unset => current,
            PatchField::Clear => None,
            PatchField::Set(v) => Some(v),
        }
    }
}

use crate::error::AikidoError;
use crate::model::{
    AdminIssueGroupView, AdminIssueView, AdminRepoView, CodeRepo, Issue, IssueGroup,
    LifecycleStatus,
};
use crate::seed::{apply_issue, apply_issue_group, insert_resolved_repo, resolve_code_repo};
use crate::state::AikidoState;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchRepo {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    active: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchIssueGroup {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    severity: Option<String>,
    #[serde(default)]
    severity_score: Option<f64>,
    #[serde(default)]
    group_status: Option<String>,
    #[serde(default)]
    status: Option<LifecycleStatus>,
    #[serde(default)]
    how_to_fix: Option<String>,
    #[serde(default)]
    related_cve_ids: Option<Vec<String>>,
    #[serde(default)]
    cascade_issues: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchIssue {
    #[serde(default)]
    status: Option<LifecycleStatus>,
    #[serde(default)]
    code_repo_branch_name: Option<String>,
    #[serde(default)]
    affected_file: PatchField<String>,
    #[serde(default)]
    affected_package: PatchField<String>,
    #[serde(default)]
    start_line: PatchField<i64>,
    #[serde(default)]
    cve_id: PatchField<String>,
    #[serde(default)]
    installed_version: PatchField<String>,
    #[serde(default)]
    patched_versions: Option<Vec<String>>,
    #[serde(default)]
    exploitability: PatchField<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeRequest {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
}

pub(crate) fn handle_admin(
    store: &ExtStore<AikidoState>,
    req: &ExtAdminRequest,
) -> ExtAdminResponse {
    let parts: Vec<&str> = req.subpath.iter().map(String::as_str).collect();
    match (&req.method, parts.as_slice()) {
        (&Method::GET, ["state"]) => read_state(store, req),
        (&Method::POST, ["reset"]) => {
            if req.query.iter().any(|(k, _)| k != "revoke_tokens") {
                return admin_error_response(&ApiError::unprocessable(
                    "unknown query parameter for aikido reset",
                ));
            }
            let mut revoke_values = req.query.all("revoke_tokens");
            let revoke = match (revoke_values.next(), revoke_values.next()) {
                (None | Some("false"), None) => false,
                (Some("true"), None) => true,
                _ => {
                    return admin_error_response(&ApiError::unprocessable(
                        "revoke_tokens must be true or false",
                    ));
                }
            };
            let now = req.clock.now();
            store.reset_with(|state, snap| {
                state.restore_from_at(snap, now);
                if revoke {
                    state.revoke_tokens(None, None);
                }
            });
            admin_empty_response()
        }
        (&Method::POST, ["code-repos"]) => create_repo(store, req),
        (&Method::PATCH, ["code-repos", raw_id]) => patch_repo(store, raw_id, &req.body),
        (&Method::DELETE, ["code-repos", raw_id]) => {
            delete_entity(store, raw_id, AikidoState::delete_repo)
        }
        (&Method::POST, ["issue-groups"]) => create_group(store, &req.body),
        (&Method::PATCH, ["issue-groups", raw_id]) => patch_group(store, raw_id, &req.body),
        (&Method::DELETE, ["issue-groups", raw_id]) => {
            delete_entity(store, raw_id, AikidoState::delete_group)
        }
        (&Method::POST, ["issues"]) => create_issue(store, &req.body),
        (&Method::PATCH, ["issues", raw_id]) => patch_issue(store, raw_id, &req.body),
        (&Method::DELETE, ["issues", raw_id]) => {
            delete_entity(store, raw_id, AikidoState::delete_issue)
        }
        (&Method::POST, ["tokens", "revoke"]) => revoke_tokens(store, &req.body),
        _ => admin_error_response(&ApiError::not_found()),
    }
}

fn read_state(store: &ExtStore<AikidoState>, req: &ExtAdminRequest) -> ExtAdminResponse {
    let now = req.clock.now();
    let payload = store
        .view(|state| {
            let clients: Vec<Value> = state
                .clients
                .values()
                .map(|c| {
                    json!({
                        "client_id": c.client_id,
                        "token_ttl_seconds": c.token_ttl_seconds,
                    })
                })
                .collect();
            let repos: Vec<AdminRepoView<'_>> = state
                .repos
                .values()
                .map(|r| AdminRepoView::from(r.as_ref()))
                .collect();
            let issue_groups: Vec<AdminIssueGroupView<'_>> = state
                .groups
                .values()
                .map(|g| AdminIssueGroupView::from(g.as_ref()))
                .collect();
            let issues: Vec<AdminIssueView<'_>> = state
                .issues
                .values()
                .map(|i| AdminIssueView::from(i.as_ref()))
                .collect();
            let active_tokens = state.tokens.values().filter(|t| t.is_active(now)).count();
            Ok::<_, AikidoError>(json!({
                "oauth_clients": clients,
                "active_tokens": active_tokens,
                "code_repos": repos,
                "issue_groups": issue_groups,
                "issues": issues,
            }))
        })
        .unwrap_or_else(|_| json!({}));
    admin_json_response(StatusCode::OK, &payload)
}

fn parse_id(raw: &str) -> Result<i64, ApiError> {
    raw.parse::<i64>()
        .map_err(|_| ApiError::unprocessable(format!("{raw:?} is not a valid integer ID")))
}

fn require_non_empty(field: &str, value: Option<&str>) -> Result<(), ApiError> {
    if value.is_some_and(|v| v.trim().is_empty()) {
        return Err(ApiError::unprocessable(format!(
            "{field} must not be empty"
        )));
    }
    Ok(())
}

fn create_repo(store: &ExtStore<AikidoState>, req: &ExtAdminRequest) -> ExtAdminResponse {
    let body = match parse_json_body(&req.body) {
        Ok(v) => v,
        Err(e) => return admin_error_response(&e),
    };
    let empty_env = |_: &str| None;
    let ctx = ExtSeedCtx {
        clock: req.clock.as_ref(),
        env: &empty_env,
        github: req.github.as_ref(),
    };
    let resolved = match resolve_code_repo(body, &ctx) {
        Ok(r) => r,
        Err(e) => return admin_error_response(&ApiError::from(e)),
    };
    match store.update_in_place(|state| insert_resolved_repo(state, resolved)) {
        Ok(repo) => admin_json_response(StatusCode::CREATED, &AdminRepoView::from(repo.as_ref())),
        Err(e) => admin_error_response(&ApiError::from(e)),
    }
}

fn patch_repo(store: &ExtStore<AikidoState>, raw_id: &str, bytes: &[u8]) -> ExtAdminResponse {
    let id = match parse_id(raw_id) {
        Ok(id) => id,
        Err(e) => return admin_error_response(&e),
    };
    let patch: PatchRepo = match parse_json_body(bytes)
        .and_then(|v| serde_json::from_value(v).map_err(|e| ApiError::unprocessable(e.to_string())))
    {
        Ok(p) => p,
        Err(e) => return admin_error_response(&e),
    };
    if let Err(e) = require_non_empty("name", patch.name.as_deref())
        .and_then(|()| require_non_empty("project", patch.project.as_deref()))
        .and_then(|()| require_non_empty("url", patch.url.as_deref()))
    {
        return admin_error_response(&e);
    }
    let updated = store.update_in_place(|state| {
        let current = state
            .repos
            .get(&id)
            .cloned()
            .ok_or(AikidoError::NotFound("code repo"))?;
        let next = CodeRepo {
            id,
            name: patch.name.unwrap_or_else(|| current.name.clone()),
            project: patch.project.unwrap_or_else(|| current.project.clone()),
            provider: patch.provider.unwrap_or_else(|| current.provider.clone()),
            url: patch.url.unwrap_or_else(|| current.url.clone()),
            branch: patch.branch.unwrap_or_else(|| current.branch.clone()),
            active: patch.active.unwrap_or(current.active),
        };
        state.replace_repo(next)
    });
    match updated {
        Ok(repo) => admin_json_response(StatusCode::OK, &AdminRepoView::from(repo.as_ref())),
        Err(e) => admin_error_response(&ApiError::from(e)),
    }
}

fn create_group(store: &ExtStore<AikidoState>, bytes: &[u8]) -> ExtAdminResponse {
    let body = match parse_json_body(bytes) {
        Ok(v) => v,
        Err(e) => return admin_error_response(&e),
    };
    match store.update_in_place(|state| apply_issue_group(state, body)) {
        Ok(group) => admin_json_response(
            StatusCode::CREATED,
            &AdminIssueGroupView::from(group.as_ref()),
        ),
        Err(e) => admin_error_response(&ApiError::from(e)),
    }
}

fn patch_group(store: &ExtStore<AikidoState>, raw_id: &str, bytes: &[u8]) -> ExtAdminResponse {
    let id = match parse_id(raw_id) {
        Ok(id) => id,
        Err(e) => return admin_error_response(&e),
    };
    let patch: PatchIssueGroup = match parse_json_body(bytes)
        .and_then(|v| serde_json::from_value(v).map_err(|e| ApiError::unprocessable(e.to_string())))
    {
        Ok(p) => p,
        Err(e) => return admin_error_response(&e),
    };
    if let Err(e) = require_non_empty("title", patch.title.as_deref())
        .and_then(|()| require_non_empty("type", patch.kind.as_deref()))
        .and_then(|()| require_non_empty("severity", patch.severity.as_deref()))
    {
        return admin_error_response(&e);
    }
    if let Some(score) = patch.severity_score
        && !score.is_finite()
    {
        return admin_error_response(&ApiError::unprocessable(
            "severity_score must be a finite number",
        ));
    }
    let updated = store.update_in_place(|state| {
        let current = state
            .groups
            .get(&id)
            .cloned()
            .ok_or(AikidoError::NotFound("issue group"))?;
        let new_status = patch.status.unwrap_or(current.status);
        let next = IssueGroup {
            id,
            code_repo_id: current.code_repo_id,
            title: patch.title.unwrap_or_else(|| current.title.clone()),
            description: patch
                .description
                .unwrap_or_else(|| current.description.clone()),
            kind: patch.kind.unwrap_or_else(|| current.kind.clone()),
            severity: patch.severity.unwrap_or_else(|| current.severity.clone()),
            severity_score: patch.severity_score.unwrap_or(current.severity_score),
            group_status: patch
                .group_status
                .unwrap_or_else(|| current.group_status.clone()),
            status: new_status,
            how_to_fix: patch
                .how_to_fix
                .unwrap_or_else(|| current.how_to_fix.clone()),
            related_cve_ids: patch
                .related_cve_ids
                .unwrap_or_else(|| current.related_cve_ids.clone()),
        };
        let saved = state.replace_group(next)?;
        if patch.status.is_some() && patch.cascade_issues.unwrap_or(true) {
            let issue_ids: Vec<i64> = state
                .issues_by_group
                .get(&id)
                .map_or_default(|set| set.iter().copied().collect());
            for issue_id in issue_ids {
                if let Some(existing) = state.issues.get(&issue_id) {
                    let mut cloned = (**existing).clone();
                    cloned.status = new_status;
                    state.issues.insert(issue_id, Arc::new(cloned));
                }
            }
        }
        Ok::<_, AikidoError>(saved)
    });
    match updated {
        Ok(group) => {
            admin_json_response(StatusCode::OK, &AdminIssueGroupView::from(group.as_ref()))
        }
        Err(e) => admin_error_response(&ApiError::from(e)),
    }
}

fn create_issue(store: &ExtStore<AikidoState>, bytes: &[u8]) -> ExtAdminResponse {
    let body = match parse_json_body(bytes) {
        Ok(v) => v,
        Err(e) => return admin_error_response(&e),
    };
    match store.update_in_place(|state| apply_issue(state, body)) {
        Ok(issue) => {
            admin_json_response(StatusCode::CREATED, &AdminIssueView::from(issue.as_ref()))
        }
        Err(e) => admin_error_response(&ApiError::from(e)),
    }
}

fn patch_issue(store: &ExtStore<AikidoState>, raw_id: &str, bytes: &[u8]) -> ExtAdminResponse {
    let id = match parse_id(raw_id) {
        Ok(id) => id,
        Err(e) => return admin_error_response(&e),
    };
    let patch: PatchIssue = match parse_json_body(bytes)
        .and_then(|v| serde_json::from_value(v).map_err(|e| ApiError::unprocessable(e.to_string())))
    {
        Ok(p) => p,
        Err(e) => return admin_error_response(&e),
    };
    let updated = store.update_in_place(|state| {
        let current = state
            .issues
            .get(&id)
            .cloned()
            .ok_or(AikidoError::NotFound("issue"))?;
        let next = Issue {
            id,
            group_id: current.group_id,
            code_repo_id: current.code_repo_id,
            code_repo_branch_name: patch
                .code_repo_branch_name
                .unwrap_or_else(|| current.code_repo_branch_name.clone()),
            status: patch.status.unwrap_or(current.status),
            affected_file: patch.affected_file.apply(current.affected_file.clone()),
            affected_package: patch
                .affected_package
                .apply(current.affected_package.clone()),
            start_line: patch.start_line.apply(current.start_line),
            cve_id: patch.cve_id.apply(current.cve_id.clone()),
            installed_version: patch
                .installed_version
                .apply(current.installed_version.clone()),
            patched_versions: patch
                .patched_versions
                .unwrap_or_else(|| current.patched_versions.clone()),
            exploitability: patch.exploitability.apply(current.exploitability.clone()),
        };
        state.replace_issue(next)
    });
    match updated {
        Ok(issue) => admin_json_response(StatusCode::OK, &AdminIssueView::from(issue.as_ref())),
        Err(e) => admin_error_response(&ApiError::from(e)),
    }
}

fn delete_entity(
    store: &ExtStore<AikidoState>,
    raw_id: &str,
    delete_fn: fn(&mut AikidoState, i64) -> Result<(), AikidoError>,
) -> ExtAdminResponse {
    let id = match parse_id(raw_id) {
        Ok(id) => id,
        Err(e) => return admin_error_response(&e),
    };
    match store.update_in_place(|state| delete_fn(state, id)) {
        Ok(()) => admin_empty_response(),
        Err(e) => admin_error_response(&ApiError::from(e)),
    }
}

fn revoke_tokens(store: &ExtStore<AikidoState>, bytes: &[u8]) -> ExtAdminResponse {
    let req: RevokeRequest = match parse_json_body(bytes)
        .and_then(|v| serde_json::from_value(v).map_err(|e| ApiError::unprocessable(e.to_string())))
    {
        Ok(r) => r,
        Err(e) => return admin_error_response(&e),
    };
    store.update_in_place(|state| {
        state.revoke_tokens(req.token.as_deref(), req.client_id.as_deref());
    });
    admin_empty_response()
}
