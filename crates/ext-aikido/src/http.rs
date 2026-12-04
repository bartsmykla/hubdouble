use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue};
use http::{HeaderMap, Method, StatusCode};
use hubdouble_ext::{
    ExtReply, ExtRequest, ExtStore, JSON_CONTENT_TYPE, Query, decode_form_component, html_escape,
};
use hubdouble_model::{Clock, equal_in_constant_time};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::AikidoError;
use crate::model::{
    CodeRepo, CodeRepoView, Issue, IssueGroup, IssueGroupView, IssueView, IssuedToken,
    LifecycleStatus,
};
use crate::state::AikidoState;

const REPO_MAX_PER_PAGE: usize = 200;
const GROUP_MAX_PER_PAGE: usize = 100;
const EXPORT_CHUNK_BYTES: usize = 64 * 1024;
const X_HAS_NEXT_PAGE: HeaderName = HeaderName::from_static("x-has-next-page");
const DUMMY_CLIENT_SECRET: &[u8] = b"hubdouble-aikido-dummy-oauth-secret";

pub(crate) const OPERATIONS: [&str; 5] = [
    "aikido/oauth/token",
    "aikido/repositories/code",
    "aikido/issue_groups/open",
    "aikido/issues/export",
    "aikido/ui/queue",
];

#[must_use]
pub(crate) fn operation_id(method: &Method, path: &str) -> &'static str {
    match (method, path) {
        (&Method::POST, "/api/oauth/token") => "aikido/oauth/token",
        (&Method::GET | &Method::HEAD, "/api/public/v1/repositories/code") => {
            "aikido/repositories/code"
        }
        (&Method::GET | &Method::HEAD, "/api/public/v1/open-issue-groups") => {
            "aikido/issue_groups/open"
        }
        (&Method::GET | &Method::HEAD, "/api/public/v1/issues/export") => "aikido/issues/export",
        (&Method::GET | &Method::HEAD, "/queue") => "aikido/ui/queue",
        _ => "",
    }
}

pub(crate) fn handle(
    store: &ExtStore<AikidoState>,
    clock: &dyn Clock,
    req: &ExtRequest,
) -> ExtReply {
    match (&req.method, req.path.as_str()) {
        (&Method::POST, "/api/oauth/token") => oauth_token(store, clock, req),
        (&Method::GET | &Method::HEAD, "/api/public/v1/repositories/code") => {
            let client_id = match require_bearer(store, clock, &req.headers) {
                Ok(id) => id,
                Err(err) => return err.into_reply(),
            };
            list_code_repos(store, &req.query).with_actor(client_id)
        }
        (&Method::GET | &Method::HEAD, "/api/public/v1/open-issue-groups") => {
            let client_id = match require_bearer(store, clock, &req.headers) {
                Ok(id) => id,
                Err(err) => return err.into_reply(),
            };
            list_open_issue_groups(store, &req.query).with_actor(client_id)
        }
        (&Method::GET | &Method::HEAD, "/api/public/v1/issues/export") => {
            let client_id = match require_bearer(store, clock, &req.headers) {
                Ok(id) => id,
                Err(err) => return err.into_reply(),
            };
            export_issues(store, &req.query).with_actor(client_id)
        }
        (&Method::GET | &Method::HEAD, "/queue") => queue_stub(store, &req.query),
        _ => ExtReply::json(
            StatusCode::NOT_FOUND,
            &json!({ "error": "not_found", "message": "Not Found" }),
        ),
    }
}

struct HttpErr {
    status: StatusCode,
    error: &'static str,
    message: String,
    oauth: bool,
}

impl HttpErr {
    fn oauth(status: StatusCode, error: &'static str, description: impl Into<String>) -> HttpErr {
        HttpErr {
            status,
            error,
            message: description.into(),
            oauth: true,
        }
    }

    fn api(status: StatusCode, error: &'static str, message: impl Into<String>) -> HttpErr {
        HttpErr {
            status,
            error,
            message: message.into(),
            oauth: false,
        }
    }

    fn into_reply(self) -> ExtReply {
        if self.oauth {
            oauth_error(self.status, self.error, &self.message)
        } else {
            api_error(self.status, self.error, &self.message)
        }
    }
}

fn oauth_error(status: StatusCode, error: &str, description: &str) -> ExtReply {
    ExtReply::json(
        status,
        &json!({ "error": error, "error_description": description }),
    )
}

fn api_error(status: StatusCode, error: &str, message: &str) -> ExtReply {
    ExtReply::json(status, &json!({ "error": error, "message": message }))
}

struct ClientCredentials {
    primary: (String, String),
    fallback: Option<(String, String)>,
}

fn parse_basic_auth(headers: &HeaderMap) -> Result<Option<ClientCredentials>, HttpErr> {
    let Some(raw) = headers.get(AUTHORIZATION) else {
        return Ok(None);
    };
    let text = raw.to_str().map_err(|_| {
        HttpErr::oauth(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Invalid Authorization header",
        )
    })?;
    let Some((scheme, encoded)) = text.trim().split_once(' ') else {
        return Err(HttpErr::oauth(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Malformed Authorization header",
        ));
    };
    if !scheme.eq_ignore_ascii_case("basic") {
        return Err(HttpErr::oauth(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Expected HTTP Basic authentication",
        ));
    }
    let decoded = STANDARD.decode(encoded.trim()).map_err(|_| {
        HttpErr::oauth(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Invalid Base64 Basic credentials",
        )
    })?;
    let pair = String::from_utf8(decoded).map_err(|_| {
        HttpErr::oauth(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Non-UTF-8 Basic credentials",
        )
    })?;
    let (raw_id, raw_secret) = pair.split_once(':').ok_or_else(|| {
        HttpErr::oauth(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Basic credentials must contain client_id:client_secret",
        )
    })?;
    let raw = (raw_id.to_owned(), raw_secret.to_owned());
    match (
        decode_form_component(raw_id),
        decode_form_component(raw_secret),
    ) {
        (Ok(decoded_id), Ok(decoded_secret)) if decoded_id != raw.0 || decoded_secret != raw.1 => {
            Ok(Some(ClientCredentials {
                primary: (decoded_id, decoded_secret),
                fallback: Some(raw),
            }))
        }
        _ => Ok(Some(ClientCredentials {
            primary: raw,
            fallback: None,
        })),
    }
}

fn authenticate_client<'a>(
    state: &'a AikidoState,
    creds: &ClientCredentials,
) -> Option<&'a crate::model::OAuthClient> {
    let check = |(id, secret): &(String, String)| -> Option<&'a crate::model::OAuthClient> {
        let client = state.clients.get(id);
        let expected = client.map_or(DUMMY_CLIENT_SECRET, |c| c.client_secret.as_bytes());
        let matched = equal_in_constant_time(secret.as_bytes(), expected);
        client.filter(|_| matched).map(Arc::as_ref)
    };
    let primary = check(&creds.primary);
    let fallback = creds.fallback.as_ref().and_then(check);
    match (primary, fallback) {
        (Some(a), Some(b)) if a.client_id != b.client_id => None,
        (Some(a), _) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

struct TokenBody {
    grant_type: Option<String>,
    form_client_id: Option<String>,
    form_client_secret: Option<String>,
}

fn parse_token_body(headers: &HeaderMap, body: &[u8]) -> Result<TokenBody, HttpErr> {
    let is_form = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.split(';').next().is_some_and(|media| {
                media
                    .trim()
                    .eq_ignore_ascii_case("application/x-www-form-urlencoded")
            })
        });
    if is_form {
        let text = std::str::from_utf8(body).map_err(|_| {
            HttpErr::oauth(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Form body must be valid UTF-8",
            )
        })?;
        let params = Query::parse_strict(text).map_err(|_| {
            HttpErr::oauth(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Form body contains invalid UTF-8 percent-encoding",
            )
        })?;
        return Ok(TokenBody {
            grant_type: params.get("grant_type").map(str::to_owned),
            form_client_id: params.get("client_id").map(str::to_owned),
            form_client_secret: params.get("client_secret").map(str::to_owned),
        });
    }
    let parsed: Value = serde_json::from_slice(body).map_err(|_| {
        HttpErr::oauth(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Problems parsing JSON",
        )
    })?;
    let Some(obj) = parsed.as_object() else {
        return Err(HttpErr::oauth(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Request body must be a JSON object",
        ));
    };
    let grant_type = match obj.get("grant_type") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => Some(String::new()),
        None => None,
    };
    Ok(TokenBody {
        grant_type,
        form_client_id: None,
        form_client_secret: None,
    })
}

enum MintOutcome {
    Minted {
        access_token: String,
        ttl: i64,
        client_id: String,
    },
    InvalidClient,
}

fn oauth_token(store: &ExtStore<AikidoState>, clock: &dyn Clock, req: &ExtRequest) -> ExtReply {
    let parsed_body = match parse_token_body(&req.headers, &req.body) {
        Ok(b) => b,
        Err(err) => return err.into_reply(),
    };
    let basic = match parse_basic_auth(&req.headers) {
        Ok(creds) => creds,
        Err(err) => return err.into_reply(),
    };
    let Some(creds) = basic.or_else(|| {
        parsed_body
            .form_client_id
            .zip(parsed_body.form_client_secret)
            .map(|primary| ClientCredentials {
                primary,
                fallback: None,
            })
    }) else {
        return oauth_error(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Missing client credentials",
        );
    };

    let now = clock.now();
    let verified =
        store.view(|state| Ok::<_, AikidoError>(authenticate_client(state, &creds).is_some()));
    match verified {
        Ok(true) => {}
        Ok(false) => {
            return oauth_error(
                StatusCode::UNAUTHORIZED,
                "invalid_client",
                "Invalid client credentials",
            );
        }
        Err(e) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                &e.to_string(),
            );
        }
    }

    if parsed_body.grant_type.as_deref() != Some("client_credentials") {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "Only grant_type=client_credentials is supported",
        );
    }

    let minted = store.update_in_place(|state| {
        let Some((client_id, ttl)) =
            authenticate_client(state, &creds).map(|c| (c.client_id.clone(), c.token_ttl_seconds))
        else {
            return Ok::<_, AikidoError>(MintOutcome::InvalidClient);
        };
        let expires_at = now
            .checked_plus_seconds(ttl)
            .ok_or_else(|| AikidoError::Invalid("token expiry timestamp overflow".to_owned()))?;
        state.prune_expired(now);
        let seq = state.next_token_seq()?;
        let token = format!("aikido_tok_{seq}_{}", Uuid::new_v4().simple());
        state.insert_token(IssuedToken {
            token: token.clone(),
            client_id: client_id.clone(),
            issued_at: now,
            expires_at: Some(expires_at),
        })?;
        Ok(MintOutcome::Minted {
            access_token: token,
            ttl,
            client_id,
        })
    });
    match minted {
        Ok(MintOutcome::Minted {
            access_token,
            ttl,
            client_id,
        }) => ExtReply::json(
            StatusCode::OK,
            &json!({
                "access_token": access_token,
                "token_type": "Bearer",
                "expires_in": ttl,
            }),
        )
        .with_actor(client_id),
        Ok(MintOutcome::InvalidClient) => oauth_error(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Invalid client credentials",
        ),
        Err(e) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            &e.to_string(),
        ),
    }
}

fn require_bearer(
    store: &ExtStore<AikidoState>,
    clock: &dyn Clock,
    headers: &HeaderMap,
) -> Result<String, HttpErr> {
    let unauthorized = || {
        HttpErr::api(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Invalid or expired access token",
        )
    };
    let raw = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(unauthorized)?;
    let (scheme, token) = raw.trim().split_once(' ').ok_or_else(unauthorized)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(unauthorized());
    }
    let token = token.trim();
    if token.is_empty() {
        return Err(unauthorized());
    }
    let now = clock.now();
    store
        .view(|state| {
            Ok::<_, AikidoError>(
                state
                    .tokens
                    .get(token)
                    .filter(|t| t.is_active(now))
                    .map(|t| t.client_id.clone()),
            )
        })
        .ok()
        .flatten()
        .ok_or_else(unauthorized)
}

fn parse_page(query: &Query) -> Result<u64, HttpErr> {
    match query.get("page") {
        None => Ok(0),
        Some(raw) => raw.trim().parse::<u64>().map_err(|_| {
            HttpErr::api(
                StatusCode::BAD_REQUEST,
                "invalid_query",
                "page must be a non-negative integer",
            )
        }),
    }
}

fn parse_per_page(query: &Query, default: usize, max: usize) -> Result<usize, HttpErr> {
    match query.get("per_page") {
        None => Ok(default),
        Some(raw) => raw
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|&n| n > 0)
            .map(|n| n.min(max))
            .ok_or_else(|| {
                HttpErr::api(
                    StatusCode::BAD_REQUEST,
                    "invalid_query",
                    "per_page must be a positive integer",
                )
            }),
    }
}

fn parse_optional_i64(query: &Query, name: &str) -> Result<Option<i64>, HttpErr> {
    match query.get(name) {
        None => Ok(None),
        Some(raw) => raw.trim().parse::<i64>().map(Some).map_err(|_| {
            HttpErr::api(
                StatusCode::BAD_REQUEST,
                "invalid_query",
                format!("{name} must be an integer"),
            )
        }),
    }
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

fn list_code_repos(store: &ExtStore<AikidoState>, query: &Query) -> ExtReply {
    let page = match parse_page(query) {
        Ok(p) => p,
        Err(err) => return err.into_reply(),
    };
    let per_page = match parse_per_page(query, REPO_MAX_PER_PAGE, REPO_MAX_PER_PAGE) {
        Ok(p) => p,
        Err(err) => return err.into_reply(),
    };
    let filter_name = query
        .get("filter_name")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let include_inactive = query
        .get("include_inactive")
        .is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1");

    let Some(start) = usize::try_from(page)
        .ok()
        .and_then(|p| p.checked_mul(per_page))
    else {
        return ExtReply::json(StatusCode::OK, &Vec::<CodeRepoView<'_>>::new());
    };
    let page_items: Vec<Arc<CodeRepo>> = store
        .view(|state| {
            let mut items = Vec::with_capacity(per_page.min(state.repos.len()));
            let mut skipped = 0usize;
            for repo in state.repos.values() {
                if !include_inactive && !repo.active {
                    continue;
                }
                if let Some(needle) = filter_name
                    && !contains_ascii_ignore_case(&repo.name, needle)
                {
                    continue;
                }
                if skipped < start {
                    skipped += 1;
                    continue;
                }
                items.push(Arc::clone(repo));
                if items.len() == per_page {
                    break;
                }
            }
            Ok::<_, AikidoError>(items)
        })
        .unwrap_or_default();

    let views: Vec<CodeRepoView<'_>> = page_items
        .iter()
        .map(|r| CodeRepoView::from(r.as_ref()))
        .collect();
    ExtReply::json(StatusCode::OK, &views)
}

fn list_open_issue_groups(store: &ExtStore<AikidoState>, query: &Query) -> ExtReply {
    let filter_repo = match parse_optional_i64(query, "filter_code_repo_id") {
        Ok(v) => v,
        Err(err) => return err.into_reply(),
    };
    let page = match parse_page(query) {
        Ok(p) => p,
        Err(err) => return err.into_reply(),
    };
    let per_page = match parse_per_page(query, GROUP_MAX_PER_PAGE, GROUP_MAX_PER_PAGE) {
        Ok(p) => p,
        Err(err) => return err.into_reply(),
    };
    let filter_type = query
        .get("filter_type")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let filter_severity = query
        .get("filter_severity")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let filter_group_status = query
        .get("filter_group_status")
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some(start) = usize::try_from(page)
        .ok()
        .and_then(|p| p.checked_mul(per_page))
    else {
        return ExtReply::json(StatusCode::OK, &Vec::<IssueGroupView<'_>>::new())
            .header(X_HAS_NEXT_PAGE, HeaderValue::from_static("false"));
    };

    let (page_items, has_next): (Vec<Arc<IssueGroup>>, bool) = store
        .view(|state| {
            let mut items = Vec::with_capacity(per_page.min(state.groups.len()));
            let mut skipped = 0usize;
            let mut has_next = false;
            let mut visit = |group: &Arc<IssueGroup>| -> bool {
                if group.status != LifecycleStatus::Open {
                    return true;
                }
                if filter_type.is_some_and(|t| !group.kind.eq_ignore_ascii_case(t)) {
                    return true;
                }
                if filter_severity.is_some_and(|s| !group.severity.eq_ignore_ascii_case(s)) {
                    return true;
                }
                if filter_group_status
                    .is_some_and(|gs| !group.group_status.eq_ignore_ascii_case(gs))
                {
                    return true;
                }
                if skipped < start {
                    skipped += 1;
                    return true;
                }
                if items.len() < per_page {
                    items.push(Arc::clone(group));
                    return true;
                }
                has_next = true;
                false
            };
            if let Some(repo_id) = filter_repo {
                if let Some(ids) = state.groups_by_repo.get(&repo_id) {
                    for id in ids {
                        if let Some(group) = state.groups.get(id)
                            && !visit(group)
                        {
                            break;
                        }
                    }
                }
            } else {
                for group in state.groups.values() {
                    if !visit(group) {
                        break;
                    }
                }
            }
            Ok::<_, AikidoError>((items, has_next))
        })
        .unwrap_or_default();

    let views: Vec<IssueGroupView<'_>> = page_items
        .iter()
        .map(|g| IssueGroupView::from(g.as_ref()))
        .collect();
    let header_value = if has_next {
        HeaderValue::from_static("true")
    } else {
        HeaderValue::from_static("false")
    };
    ExtReply::json(StatusCode::OK, &views).header(X_HAS_NEXT_PAGE, header_value)
}

fn export_issues(store: &ExtStore<AikidoState>, query: &Query) -> ExtReply {
    let format = query.get("format").map_or("json", str::trim);
    if !format.eq_ignore_ascii_case("json") {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_format",
            "Unsupported export format; only 'json' is supported",
        );
    }
    let filter_repo = match parse_optional_i64(query, "filter_code_repo_id") {
        Ok(v) => v,
        Err(err) => return err.into_reply(),
    };
    let filter_group = match parse_optional_i64(query, "filter_group_id") {
        Ok(v) => v,
        Err(err) => return err.into_reply(),
    };
    let statuses: Option<Vec<LifecycleStatus>> = match query.get("filter_status") {
        None => None,
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => {
            let mut parsed = Vec::new();
            for part in raw.split(',') {
                let Some(s) = LifecycleStatus::parse(part) else {
                    return api_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_query",
                        &format!("unsupported filter_status {part:?}"),
                    );
                };
                parsed.push(s);
            }
            Some(parsed)
        }
    };
    let filter_severity = query
        .get("filter_severity")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let filter_type = query
        .get("filter_issue_type")
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let matched: Vec<Arc<Issue>> = store
        .view(|state| {
            let mut items = Vec::new();
            let push_if = |issue: &Arc<Issue>, out: &mut Vec<Arc<Issue>>| {
                if filter_repo.is_some_and(|r| issue.code_repo_id != r) {
                    return;
                }
                if filter_group.is_some_and(|g| issue.group_id != g) {
                    return;
                }
                if let Some(allowed) = &statuses
                    && !allowed.contains(&issue.status)
                {
                    return;
                }
                if filter_severity.is_some() || filter_type.is_some() {
                    let Some(group) = state.groups.get(&issue.group_id) else {
                        return;
                    };
                    if filter_severity.is_some_and(|s| !group.severity.eq_ignore_ascii_case(s)) {
                        return;
                    }
                    if filter_type.is_some_and(|t| !group.kind.eq_ignore_ascii_case(t)) {
                        return;
                    }
                }
                out.push(Arc::clone(issue));
            };
            if let Some(group_id) = filter_group {
                if let Some(ids) = state.issues_by_group.get(&group_id) {
                    for id in ids {
                        if let Some(issue) = state.issues.get(id) {
                            push_if(issue, &mut items);
                        }
                    }
                }
            } else if let Some(repo_id) = filter_repo {
                if let Some(ids) = state.issues_by_repo.get(&repo_id) {
                    for id in ids {
                        if let Some(issue) = state.issues.get(id) {
                            push_if(issue, &mut items);
                        }
                    }
                }
            } else {
                for issue in state.issues.values() {
                    push_if(issue, &mut items);
                }
            }
            Ok::<_, AikidoError>(items)
        })
        .unwrap_or_default();

    serialize_issue_export(matched)
}

fn serialize_issue_export(issues: Vec<Arc<Issue>>) -> ExtReply {
    if issues.len() <= 256 {
        let views: Vec<IssueView<'_>> =
            issues.iter().map(|i| IssueView::from(i.as_ref())).collect();
        return ExtReply::json(StatusCode::OK, &views);
    }
    let mut idx = 0usize;
    let mut done = false;
    ExtReply::stream(
        StatusCode::OK,
        JSON_CONTENT_TYPE,
        Box::new(move || {
            if done {
                return None;
            }
            let mut chunk = Vec::with_capacity(EXPORT_CHUNK_BYTES + 512);
            if idx == 0 {
                chunk.push(b'[');
            }
            while idx < issues.len() {
                if idx > 0 {
                    chunk.push(b',');
                }
                let written =
                    serde_json::to_writer(&mut chunk, &IssueView::from(issues[idx].as_ref()));
                debug_assert!(
                    written.is_ok(),
                    "IssueView JSON serialization is infallible"
                );
                idx += 1;
                if chunk.len() >= EXPORT_CHUNK_BYTES {
                    return Some(Bytes::from(chunk));
                }
            }
            chunk.push(b']');
            done = true;
            Some(Bytes::from(chunk))
        }),
    )
}

fn queue_stub(store: &ExtStore<AikidoState>, query: &Query) -> ExtReply {
    let Some(raw_id) = query
        .get("sidebarIssue")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        let open_count = store
            .view(|s| {
                Ok::<_, AikidoError>(
                    s.issues
                        .values()
                        .filter(|i| i.status == LifecycleStatus::Open)
                        .count(),
                )
            })
            .unwrap_or(0);
        let html = format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>Aikido Queue</title></head>\
             <body><h1>Aikido Queue</h1><p>Open issues: {open_count}</p></body></html>"
        );
        return ExtReply::html(StatusCode::OK, html);
    };
    let Ok(id) = raw_id.parse::<i64>() else {
        return ExtReply::html(
            StatusCode::NOT_FOUND,
            "<!doctype html><html><body><h1>Issue not found</h1></body></html>",
        );
    };
    let found = store
        .view(|state| {
            if let Some(issue) = state.issues.get(&id) {
                let title = state
                    .groups
                    .get(&issue.group_id)
                    .map_or("Issue", |g| g.title.as_str());
                return Ok::<_, AikidoError>(Some((
                    issue.id,
                    title.to_owned(),
                    issue.cve_id.clone(),
                    issue.affected_file.clone(),
                )));
            }
            if let Some(group) = state.groups.get(&id) {
                return Ok(Some((
                    group.id,
                    group.title.clone(),
                    group.related_cve_ids.first().cloned(),
                    None,
                )));
            }
            Ok(None)
        })
        .ok()
        .flatten();
    let Some((resolved_id, title, cve, file)) = found else {
        return ExtReply::html(
            StatusCode::NOT_FOUND,
            "<!doctype html><html><body><h1>Issue not found</h1></body></html>",
        );
    };
    let title = html_escape(&title);
    let cve_line = cve
        .as_deref()
        .map_or_default(|c| format!("<p>CVE: {}</p>", html_escape(c)));
    let file_line = file
        .as_deref()
        .map_or_default(|f| format!("<p>File: {}</p>", html_escape(f)));
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Aikido Issue #{resolved_id}</title></head>\
         <body><h1>{title}</h1><p>Issue ID: {resolved_id}</p>{cve_line}{file_line}</body></html>"
    );
    ExtReply::html(StatusCode::OK, html)
}
