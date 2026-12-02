use std::ops::Range;
use std::sync::Arc;

use http::StatusCode;
use http::header::{LINK, LOCATION};
use hubdouble_model::{ApiError, Environment, FieldError, node_id};
use hubdouble_render::escape;
use hubdouble_rest::{Ctx, Page, Reply};
use serde::{Deserialize, Serialize};

use crate::deployments::{object_body, present};
use crate::environments::found;
use crate::rows::{BRANCH_POLICY, BranchPattern, BranchPatterns, Protections, RefKind};

const RESOURCE: &str = "GateBranchPolicy";

#[derive(Serialize)]
struct PolicyView<'a> {
    id: i64,
    node_id: String,
    name: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
}

fn view(policy: &BranchPattern) -> PolicyView<'_> {
    PolicyView {
        id: policy.id,
        node_id: node_id::encode_legacy(BRANCH_POLICY, policy.id),
        name: &policy.name,
        kind: policy.kind.as_str(),
    }
}

#[derive(Serialize)]
struct Listed<'a> {
    total_count: usize,
    branch_policies: Vec<PolicyView<'a>>,
}

pub(crate) fn window(ctx: &Ctx<'_>, len: usize) -> Result<(Page, Range<usize>), ApiError> {
    let asked = ctx.page_params()?;
    let start = (asked.page - 1).saturating_mul(asked.per_page).min(len);
    Ok((asked, start..start.saturating_add(asked.per_page).min(len)))
}

pub(crate) fn linked(
    ctx: &Ctx<'_>,
    asked: Page,
    len: usize,
    reply: Reply,
) -> Result<Reply, ApiError> {
    let Page { page, per_page } = asked;
    if len == 0 {
        return Ok(reply);
    }
    match ctx.link_header(page, len.div_ceil(per_page)) {
        Some(link) => reply.header(LINK, &link),
        None => Ok(reply),
    }
}

pub(crate) fn invalid(resource: &str, field: &str, code: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: resource.to_owned(),
        field: field.to_owned(),
        code: code.to_owned(),
        message: None,
        value: None,
    })
}

pub(crate) fn leading_id(segment: &str) -> Result<i64, ApiError> {
    if segment.contains('\0') {
        return Err(ApiError::not_found());
    }
    let text = segment.trim_start_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']);
    let text = text.strip_prefix('+').unwrap_or(text);
    let bytes = text.as_bytes();
    let mut id: i64 = 0;
    let mut read = 0;
    for (at, byte) in bytes.iter().enumerate() {
        let separates = *byte == b'_'
            && at > 0
            && bytes[at - 1].is_ascii_digit()
            && bytes.get(at + 1).is_some_and(u8::is_ascii_digit);
        if separates {
            continue;
        }
        if !byte.is_ascii_digit() {
            break;
        }
        id = id
            .checked_mul(10)
            .and_then(|id| id.checked_add(i64::from(byte - b'0')))
            .ok_or_else(ApiError::not_found)?;
        read += 1;
    }
    if read == 0 {
        return Err(ApiError::not_found());
    }
    Ok(id)
}

fn selected(ctx: &Ctx<'_>) -> Result<Arc<Environment>, ApiError> {
    let environment = found(ctx)?;
    ctx.tx()
        .table::<Protections>()
        .get(environment.id)
        .and_then(|p| p.branch_policy)
        .filter(|p| p.custom_branch_policies)
        .map(|_| environment)
        .ok_or_else(ApiError::not_found)
}

fn policy(ctx: &Ctx<'_>, environment: &Environment) -> Result<Arc<BranchPattern>, ApiError> {
    ctx.tx()
        .table::<BranchPatterns>()
        .get(leading_id(ctx.param("branch_policy_id")?)?)
        .filter(|p| p.environment_id == environment.id)
        .cloned()
        .ok_or_else(ApiError::not_found)
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let environment = selected(ctx)?;
    let mut rows: Vec<&Arc<BranchPattern>> = ctx
        .tx()
        .table::<BranchPatterns>()
        .children(environment.id)
        .collect();
    rows.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    let (page, shown) = window(ctx, rows.len())?;
    let reply = Reply::json(&Listed {
        total_count: rows.len(),
        branch_policies: rows[shown].iter().map(|p| view(p)).collect(),
    })?;
    linked(ctx, page, rows.len(), reply)
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let environment = selected(ctx)?;
    let held = policy(ctx, &environment)?;
    Reply::json(&view(&held))
}

#[derive(Deserialize)]
struct Rename {
    #[serde(default, deserialize_with = "present")]
    name: Option<String>,
}

#[derive(Deserialize)]
struct Body {
    #[serde(default, deserialize_with = "present")]
    name: Option<String>,
    #[serde(rename = "type", default, deserialize_with = "present")]
    kind: Option<String>,
}

fn pattern(name: Option<String>) -> Result<String, ApiError> {
    let name = name
        .ok_or_else(|| ApiError::unprocessable("Invalid request.\n\n\"name\" wasn't supplied."))?;
    if name.trim().is_empty() {
        return Err(invalid(RESOURCE, "name", "missing_field"));
    }
    Ok(name)
}

fn taken(ctx: &Ctx<'_>, environment: i64, name: &str, kind: RefKind, but: Option<i64>) -> bool {
    ctx.tx()
        .table::<BranchPatterns>()
        .children(environment)
        .any(|p| p.name == name && p.kind == kind && Some(p.id) != but)
}

pub(crate) fn create(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let environment = selected(ctx)?;
    object_body(ctx)?;
    let body: Body = ctx.body()?;
    let name = pattern(body.name)?;
    let kind = match body.kind.as_deref() {
        None => RefKind::Branch,
        Some(text) => RefKind::parse(text).ok_or_else(|| {
            ApiError::unprocessable(
                "Invalid request.\n\n\"type\" is not a member of [\"branch\", \"tag\"].",
            )
        })?,
    };
    if taken(ctx, environment.id, &name, kind, None) {
        let list = format!(
            "{}/repositories/{}/environments/{}/deployment-branch-policies",
            ctx.urls().api,
            environment.repo_id,
            escape(&environment.name)
        );
        return Reply::empty()
            .status(StatusCode::SEE_OTHER)
            .header(LOCATION, &list);
    }
    let tx = ctx.tx_mut()?;
    let id = tx.next_id();
    let created = tx.table_mut::<BranchPatterns>().insert(BranchPattern {
        id,
        repo_id: environment.repo_id,
        environment_id: environment.id,
        name,
        kind,
    })?;
    Reply::json(&view(&created))
}

pub(crate) fn update(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let environment = selected(ctx)?;
    let held = policy(ctx, &environment)?;
    object_body(ctx)?;
    let body: Rename = ctx.body()?;
    let name = pattern(body.name)?;
    if taken(ctx, environment.id, &name, held.kind, Some(held.id)) {
        return Err(invalid(RESOURCE, "name", "already_exists"));
    }
    let renamed = BranchPattern {
        name,
        ..BranchPattern::clone(&held)
    };
    ctx.tx_mut()?
        .table_mut::<BranchPatterns>()
        .replace(renamed.clone())?;
    Reply::json(&view(&renamed))
}

pub(crate) fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let environment = selected(ctx)?;
    let held = policy(ctx, &environment)?;
    ctx.tx_mut()?.table_mut::<BranchPatterns>().remove(held.id);
    Ok(Reply::empty())
}
