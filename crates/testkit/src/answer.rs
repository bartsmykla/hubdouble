//! The check every REST answer the test kit receives goes through. The operation comes from the
//! request method and path through the pinned description's own path templates, never through
//! hubdouble's router; the status must be one the operation documents or one GitHub's docs
//! prose gives every operation; the body must match that status's schema; and the headers must
//! be the ones GitHub's docs say every answer has.

use std::sync::LazyLock;

use http::HeaderMap;
use serde_json::Value;

use crate::validate::{OPENAPI, at_api_version, openapi_schema, resolve};

const MANY: [&str; 6] = ["ref", "path", "branch", "basehead", "tag", "tree_sha"];

const PROSE_STATUSES: [u16; 8] = [304, 400, 401, 403, 404, 415, 422, 429];

const PROSE_REDIRECTS: [u16; 3] = [301, 302, 307];

const RAW_BY_CONTENT: [(&str, [&str; 2]); 1] =
    [("git/get-blob", ["text/plain", "application/octet-stream"])];

const UNDOCUMENTED_FORMS: [(&str, &[&str]); 6] = [
    ("pulls/get", &["diff", "patch"]),
    ("repos/get-content", &["raw"]),
    ("repos/get-readme", &["raw", "html"]),
    ("repos/get-readme-in-directory", &["raw", "html"]),
    ("gitignore/get-template", &["raw"]),
    ("licenses/get-for-repo", &["raw", "html"]),
];

const FORMS: [&str; 5] = ["diff", "patch", "sha", "raw", "html"];

/// An answer where live GitHub differs from its docs, and live GitHub wins.
struct LiveEvidence {
    operation_id: &'static str,
    status: u16,
    /// The read that shows the live answer, and the day it ran.
    command: &'static str,
    date: &'static str,
}

/// The only answers whose documented error body may be empty: each key accepts an empty body
/// and nothing else.
const EMPTY_BODY_ON_LIVE_GITHUB: [LiveEvidence; 1] = [LiveEvidence {
    operation_id: "repos/list-commits",
    status: 500,
    command: "gh api -i 'repos/cli/cli/commits?since=garbage'",
    date: "2026-11-24",
}];

/// The only answers whose error body may leave out `documentation_url`.
const NO_DOCS_ON_LIVE_GITHUB: [LiveEvidence; 1] = [LiveEvidence {
    operation_id: "repos/create-commit-status",
    status: 422,
    command: "gh api repos/renovatebot/renovate/issues/44119 --jq .body",
    date: "2026-11-25",
}];

const UNDESCRIBED_BY_CLIENT_EVIDENCE: [LiveEvidence; 4] = [
    LiveEvidence {
        operation_id: "actions/create-repo-variable",
        status: 409,
        command: "gh api repos/cli/cli/contents/pkg/cmd/variable/set/http.go",
        date: "2026-12-02",
    },
    LiveEvidence {
        operation_id: "actions/create-environment-variable",
        status: 409,
        command: "gh api repos/cli/cli/contents/pkg/cmd/variable/set/http.go",
        date: "2026-12-02",
    },
    LiveEvidence {
        operation_id: "actions/create-org-variable",
        status: 409,
        command: "gh api repos/cli/cli/contents/pkg/cmd/variable/set/http.go",
        date: "2026-12-02",
    },
    LiveEvidence {
        operation_id: "actions/set-selected-repos-for-org-secret",
        status: 409,
        command: "gh api repos/cli/cli/pulls/10613",
        date: "2026-12-05",
    },
];

fn client_undescribed(id: &str, status: u16) -> bool {
    UNDESCRIBED_BY_CLIENT_EVIDENCE
        .iter()
        .any(|e| e.operation_id == id && e.status == status && !e.command.is_empty())
}

/// The only answers whose error body is the empty object `{}`, which their documented schema
/// also gives, in place of a message. The same status of a missing resource answers the usual
/// error body, as live `gh api -i gists/00000000000000000000000000000000/star` did, and that
/// body is checked as an error body only.
const EMPTY_OBJECT_ON_LIVE_GITHUB: [LiveEvidence; 1] = [LiveEvidence {
    operation_id: "gists/check-is-starred",
    status: 404,
    command: "gh api -i gists/6cad326836d38bd3a7ae/star",
    date: "2026-12-02",
}];

fn live_empty_object(id: &str, status: u16) -> bool {
    EMPTY_OBJECT_ON_LIVE_GITHUB
        .iter()
        .any(|e| e.operation_id == id && e.status == status && !e.command.is_empty())
}

fn live_without_docs(id: &str, status: u16) -> bool {
    NO_DOCS_ON_LIVE_GITHUB
        .iter()
        .any(|e| e.operation_id == id && e.status == status && !e.command.is_empty())
}

fn live_empty_body(id: &str, status: u16) -> Option<&'static LiveEvidence> {
    EMPTY_BODY_ON_LIVE_GITHUB
        .iter()
        .find(|e| e.operation_id == id && e.status == status)
        .filter(|e| !e.command.is_empty() && !e.date.is_empty())
}

const EVERY_ANSWER: [&str; 7] = [
    "x-github-request-id",
    "x-github-media-type",
    "x-ratelimit-limit",
    "x-ratelimit-remaining",
    "x-ratelimit-reset",
    "x-ratelimit-used",
    "x-ratelimit-resource",
];

/// What an authenticated `304` or `412` leaves out on live GitHub: `gh api -i
/// 'repos/cli/cli/issues?per_page=1'` with its `ETag` in `If-None-Match` and with `If-Match:
/// "other"`, and `gh api -i graphql -H 'If-Match: "other"'` (2026-11-25).
const BARE_ON_LIVE_GITHUB: [&str; 4] = [
    "x-github-media-type",
    "x-oauth-scopes",
    "x-accepted-oauth-scopes",
    "link",
];

enum Segment {
    Literal(String),
    One,
    Many,
}

struct Template {
    path: &'static str,
    segments: Vec<Segment>,
    methods: Vec<(String, &'static Value)>,
}

static TEMPLATES: LazyLock<Vec<Template>> = LazyLock::new(|| {
    let doc: &'static Value = &OPENAPI.doc;
    doc.get("paths")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(path, item)| Template {
            path: path.as_str(),
            segments: path
                .trim_start_matches('/')
                .split('/')
                .map(
                    |s| match s.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                        Some(name) if MANY.contains(&name) => Segment::Many,
                        Some(_) => Segment::One,
                        None => Segment::Literal(s.to_owned()),
                    },
                )
                .collect(),
            methods: item
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(_, op)| op.get("operationId").is_some())
                .map(|(m, op)| (m.to_ascii_uppercase(), op))
                .collect(),
        })
        .collect()
});

fn matches(segments: &[Segment], parts: &[&str]) -> bool {
    let Some((segment, rest)) = segments.split_first() else {
        return parts.is_empty();
    };
    match segment {
        Segment::Literal(l) => parts.first() == Some(&l.as_str()) && matches(rest, &parts[1..]),
        Segment::One => parts.first().is_some_and(|p| !p.is_empty()) && matches(rest, &parts[1..]),
        Segment::Many => (1..=parts.len()).any(|n| {
            let (last, before) = parts[..n].split_last().unwrap_or((&"", &[]));
            let last_ok = !last.is_empty() || rest.is_empty();
            last_ok && before.iter().all(|p| !p.is_empty()) && matches(rest, &parts[n..])
        }),
    }
}

fn rank(t: &Template) -> Vec<u8> {
    t.segments
        .iter()
        .map(|s| match s {
            Segment::Literal(_) => 2,
            Segment::One => 1,
            Segment::Many => 0,
        })
        .collect()
}

/// An operation of the pinned description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Operation {
    pub id: &'static str,
    /// The description's path template, `/repos/{owner}/{repo}`.
    pub template: &'static str,
    op: &'static Value,
}

impl Operation {
    /// Whether the pinned description lists `status` among the operation's responses.
    #[must_use]
    pub fn documents(&self, status: u16) -> bool {
        self.op
            .get("responses")
            .and_then(|r| r.get(status.to_string()))
            .is_some()
    }
}

/// The operation `method` and the escaped API `path` (no `/api/v3` prefix, no query) resolve
/// to: among the templates that match and take the method, the one with a literal segment
/// where the others have a parameter, earliest first, and the longest on a tie.
#[must_use]
pub fn resolve_operation(method: &str, path: &str) -> Option<Operation> {
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    TEMPLATES
        .iter()
        .filter(|t| matches(&t.segments, &parts))
        .filter_map(|t| {
            t.methods
                .iter()
                .find(|(m, _)| m == method)
                .map(|(_, op)| (rank(t), t.path, *op))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .and_then(|(_, template, op)| {
            Some(Operation {
                id: op.get("operationId")?.as_str()?,
                template,
                op,
            })
        })
}

/// One REST request and its answer, as the client saw them.
pub struct Exchange<'a> {
    pub method: &'a str,
    /// The URL path as sent, escaped, with the `/api/v3` prefix when the client has it.
    pub path: &'a str,
    /// The URL query as sent, without the `?`.
    pub query: &'a str,
    pub request_headers: &'a HeaderMap,
    pub request_body: &'a [u8],
    pub status: u16,
    pub headers: &'a HeaderMap,
    pub body: &'a [u8],
}

/// A checked answer: the route as `docs/inventory/rest-routes.txt` writes it, and the status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub route: String,
    pub status: u16,
}

pub(crate) fn header<'h>(headers: &'h HeaderMap, name: &str) -> &'h str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

fn joined_header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get_all(name)
        .iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn media_type(value: &str) -> &str {
    value.split(';').next().unwrap_or("").trim()
}

pub(crate) fn is_json(media: &str) -> bool {
    media == "application/json" || media.ends_with("+json")
}

fn accept_ranges(asked: &str) -> impl Iterator<Item = &str> {
    let mut rest = Some(asked);
    std::iter::from_fn(move || {
        let text = rest?;
        let (mut quoted, mut escaped) = (false, false);
        for (at, c) in text.char_indices() {
            match c {
                _ if escaped => escaped = false,
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                ',' if !quoted => {
                    rest = Some(&text[at + 1..]);
                    return Some(&text[..at]);
                }
                _ => {}
            }
        }
        rest = None;
        Some(text)
    })
}

fn after_github<'a>(id: &str, media: &'a str) -> Option<&'a str> {
    let (_, subtype) = media.split_once('/')?;
    let (vnd, rest) = subtype.split_at_checked(4)?;
    let (github, rest) = rest.split_at_checked(6)?;
    let vnd = vnd == "vnd." || id == "repos/get-content" && vnd.eq_ignore_ascii_case("vnd.");
    (vnd && github.eq_ignore_ascii_case("github")).then_some(rest)
}

fn github_media_variant<'a>(id: &str, media: &'a str) -> Option<&'a str> {
    let variant = after_github(id, media)?.strip_prefix('.')?;
    Some(variant.strip_prefix("v3.").unwrap_or(variant))
}

/// The API path: the URL path without the `/api/v3` prefix of an enterprise base URL.
#[must_use]
pub fn api_path(path: &str) -> &str {
    match path.strip_prefix("/api/v3") {
        Some("") => "/",
        Some(rest) if rest.starts_with('/') => rest,
        _ => path,
    }
}

/// Checks one REST answer. `registered` says whether hubdouble implements an operation, the
/// only case where its `501` is allowed.
///
/// The rules and where they come from:
///
/// - Path parameters `ref`, `path`, `branch`, `basehead` and `tag` hold slashes, as on GitHub.
/// - Every operation may also answer what the docs prose gives every endpoint: `304` for a
///   conditional `GET` with an empty body
///   (<https://docs.github.com/en/rest/using-the-rest-api/best-practices-for-using-the-rest-api#use-conditional-requests>);
///   `400` for a body that is not JSON or not an object and for an unknown
///   `X-GitHub-Api-Version`, `403` and `429` for rate limits, `403` for a token without the
///   permission, `404` for a resource the actor cannot see or a method the route does not take,
///   `422` for a request that fails validation
///   (<https://docs.github.com/en/rest/using-the-rest-api/troubleshooting-the-rest-api>); and
///   `401` for invalid credentials
///   (<https://docs.github.com/en/rest/authentication/authenticating-to-the-rest-api>). Live
///   GitHub also answers `415` to an `Accept` header without a range it serves (GET reads of
///   2026-11-24, `github/rest-api-description` issue 4427), and `412` with an empty body to an
///   authenticated `GET` whose `If-Match` or `If-Unmodified-Since` fails (2026-11-25, RFC 9110
///   section 13.1). To such an `Accept` only `415` passes, or the `401` of the credentials and
///   sign-in checks that come before it: a request with credentials, or an anonymous write or
///   read of a `/user`, `/app` or `/installation` route, of one whose docs require a JWT
///   (plan section 4.7), or of one that `docs/inventory/rest-permissions.tsv` marks neither
///   `public_read` nor `permissionless` (GET reads of 2026-11-29: the hooks of a public and of a
///   missing repository and the teams of an organization answer `401`, their issues `415`). A
///   `415` to any other `Accept` fails.
/// - Every error body has `message`, `documentation_url` and `status` as text, and on a `422`
///   each of `errors` has `resource`, `code`, and `field` unless the code is `custom` (plan
///   section 4.7, the troubleshooting page's "Validation failed").
/// - Every answer has `X-GitHub-Request-Id`, `X-GitHub-Media-Type` and the five
///   `X-RateLimit-*` headers, `X-RateLimit-Remaining` never `0`
///   (<https://docs.github.com/en/rest/using-the-rest-api/getting-started-with-the-rest-api#about-the-response-code-and-headers>,
///   <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api#checking-the-status-of-your-rate-limit>),
///   and `Location` where the operation documents it. An authenticated
///   `304` or `412` has no `X-GitHub-Media-Type`, `X-OAuth-Scopes`, `X-Accepted-OAuth-Scopes`
///   or `Link`, as live GitHub answered on 2026-11-25.
///   `X-GitHub-Api-Version-Selected` names the selected version unless GitHub rejects the version.
/// - A non-JSON body answers only a documented media type or the one `Accept` asked for.
/// - Routes outside the bundle are checked against their own docs: `/_blobs/{id}` (plan
///   sections 4.1 and 4.8), the Actions OIDC discovery (`OpenID` Connect Discovery 1.0 section
///   3), its JWKS (RFC 7517) and the runtime token `{"value"}`
///   (<https://docs.github.com/en/actions/reference/security/oidc#methods-for-requesting-the-oidc-token>),
///   OAuth and the device flow
///   (<https://docs.github.com/en/apps/oauth-apps/building-oauth-apps/authorizing-oauth-apps>),
///   `GET /repositories/{repository_id}` against `repos/get`, which go-github v93 calls
///   it (`Repositories.GetByID`, `github/repos.go`), and
///   `GET /organizations/{org_id}/public_members/{username}` against
///   `orgs/check-public-membership-for-user`, where GitHub redirects
///   `GET /orgs/{org}/members/{username}` for a caller outside the org, and
///   `POST /repos/{owner}/{repo}/hooks/{hook_id}/test` against `repos/test-push-webhook`,
///   the `test_url` GitHub renders in a hook. Each is recorded
///   under its own route. GraphQL is checked by its own client.
/// - `/repositories/{id}/...` and `/organizations/{id}/...` are checked against the
///   `/repos/{owner}/{repo}/...` and `/orgs/{org}/...` operation they alias, and every `Link`
///   URL of a repository or organization answer has that by-ID form, as api.github.com writes
///   it; any other `Link` URL keeps the request path. A by-ID segment the server refuses (not
///   digits, past `i64`, or a sign except the `+` of `GET /repositories/{repository_id}`)
///   takes no answer below `400`, and any error is checked as at a known ID.
/// - A `HEAD` request is checked against the `GET` route the server answers it from, and its
///   answer has an empty body.
/// - A path or query with a `%` that two hex digits do not follow (RFC 3986 section 2.1)
///   takes only GitHub's invalid-request `400`, whose `documentation_url` is
///   `https://developer.github.com/v3/`, before the API version, the body and the route (live `GET /zen%ZZ` with `X-GitHub-Api-Version: 2019-01-01`, 2026-11-28), at
///   every path but GraphQL `GET`, `HEAD` and `POST`, `/_hubdouble`, `/healthz`, `/readyz`
///   and `/_blobs/`. `/login/` takes the same API answer, where github.com answers an empty
///   `400`.
///
/// # Errors
///
/// Every way the answer differs from GitHub's docs.
pub fn check(x: &Exchange<'_>, registered: &dyn Fn(&str) -> bool) -> Result<Checked, Vec<String>> {
    let path = api_path(x.path);
    if x.method == "HEAD" && !x.body.is_empty() {
        return Err(vec![format!("HEAD {path} answered a body")]);
    }
    if escape_checked(x, path) && (invalid_escape(path) || invalid_escape(x.query)) {
        return invalid_request(x, path);
    }
    if let Some(result) = outside_the_bundle(x, path) {
        return result;
    }
    let read_as = if x.method == "HEAD" { "GET" } else { x.method };
    let lookup = |path: &str| match ALIASED_ROUTES
        .iter()
        .find(|(method, route, _)| read_as == *method && segments_eq(path, route))
    {
        Some((method, route, alias)) => Some(
            resolve_operation(method, alias)
                .map(|op| (format!("{method} {route}"), op, refused_id(route, path)))
                .ok_or_else(|| vec![format!("the description has no {method} {alias}")]),
        ),
        None => resolve_operation(read_as, path)
            .map(|op| Ok((format!("{read_as} {}", op.template), op, false))),
    };
    let (route, op, refused) = lookup(path)
        .or_else(|| {
            let (alias, refused) = by_id_alias(path)?;
            Some(lookup(&alias)?.map(|(route, op, _)| (route, op, refused)))
        })
        .ok_or_else(|| vec![format!("{} {path} resolves to no operation", x.method)])??;
    if refused && x.status < 400 {
        return Err(vec![format!(
            "{route} answered {} at a by-ID path the server refuses",
            x.status
        )]);
    }
    check_operation(x, op, registered).map(|status| Checked { route, status })
}

fn escape_checked(x: &Exchange<'_>, path: &str) -> bool {
    let graphql = matches!(x.method, "GET" | "HEAD" | "POST")
        && (path == "/graphql" || x.path == "/api/graphql");
    !(graphql || before_the_api(x.path))
}

fn before_the_api(raw: &str) -> bool {
    raw == "/healthz"
        || raw == "/readyz"
        || raw == "/_hubdouble"
        || raw.starts_with("/_hubdouble/")
        || raw.starts_with("/_blobs/")
}

fn invalid_escape(raw: &str) -> bool {
    raw.split('%').skip(1).any(|after| {
        !after
            .get(..2)
            .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

fn invalid_request(x: &Exchange<'_>, path: &str) -> Result<Checked, Vec<String>> {
    const ID: &str = "an invalid percent escape";
    const INVALID_REQUEST_DOCS: &str = "https://developer.github.com/v3/";
    let mut errors = Vec::new();
    if x.status == 400 {
        for name in EVERY_ANSWER {
            if header(x.headers, name).is_empty() {
                errors.push(format!("{ID}: no {name} header"));
            }
        }
        errors.extend(version_error(x, ID));
        if header(x.headers, "x-ratelimit-remaining") == "0" {
            errors.push(format!("{ID}: x-ratelimit-remaining is 0"));
        }
        if !is_json(media_type(header(x.headers, "content-type"))) {
            errors.push(format!("{ID}: the 400 is not JSON"));
        }
        if x.method != "HEAD" {
            errors.extend(error_body_with(x, ID, false));
            let docs = serde_json::from_slice::<Value>(x.body)
                .ok()
                .and_then(|b| b.get("documentation_url")?.as_str().map(str::to_owned));
            if docs.as_deref() != Some(INVALID_REQUEST_DOCS) {
                errors.push(format!(
                    "{ID}: documentation_url {docs:?} is not {INVALID_REQUEST_DOCS}"
                ));
            }
        }
    } else {
        errors.push(format!("{ID}: {} where GitHub answers 400", x.status));
    }
    if errors.is_empty() {
        Ok(Checked {
            route: format!("{} {path}", x.method),
            status: x.status,
        })
    } else {
        Err(errors)
    }
}

fn refused_id(route: &str, path: &str) -> bool {
    let signed = route == "/repositories/{repository_id}";
    (signed || route.starts_with("/organizations/"))
        && path
            .split('/')
            .nth(2)
            .and_then(|id| by_id(id, signed))
            .is_none()
}

const ALIASED_ROUTES: [(&str, &str, &str); 6] = [
    ("GET", "/repositories/{repository_id}", "/repos/o/r"),
    ("PATCH", "/repositories/{repository_id}", "/repos/o/r"),
    ("DELETE", "/repositories/{repository_id}", "/repos/o/r"),
    ("GET", "/user/{account_id}/repos", "/users/u/repos"),
    (
        "GET",
        "/organizations/{org_id}/public_members/{username}",
        "/orgs/o/public_members/u",
    ),
    (
        "POST",
        "/repos/{owner}/{repo}/hooks/{hook_id}/test",
        "/repos/o/r/hooks/1/tests",
    ),
];

pub(crate) fn by_id(raw: &str, signed: bool) -> Option<i64> {
    let id = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .ok()?;
    let digits = if signed {
        id.strip_prefix('+').unwrap_or(&id)
    } else {
        &id
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn by_id_alias(path: &str) -> Option<(String, bool)> {
    let numbered = |prefix: &str| {
        let (id, tail) = path.strip_prefix(prefix)?.split_once('/')?;
        Some((tail, by_id(id, false).is_none()))
    };
    numbered("/repositories/")
        .map(|(tail, refused)| (format!("/repos/o/r/{tail}"), refused))
        .or_else(|| {
            numbered("/organizations/").map(|(tail, refused)| (format!("/orgs/o/{tail}"), refused))
        })
        .or_else(|| numbered("/user/").map(|(tail, refused)| (format!("/users/u/{tail}"), refused)))
}

fn by_id_form(path: &str) -> Option<(&'static str, &str)> {
    let tail = |prefix: &str, skip: usize| {
        path.strip_prefix(prefix)
            .and_then(|rest| rest.splitn(skip + 1, '/').nth(skip))
    };
    tail("/repos/", 2)
        .or_else(|| tail("/repositories/", 1))
        .map(|t| ("/repositories/", t))
        .or_else(|| {
            tail("/orgs/", 1)
                .or_else(|| tail("/organizations/", 1))
                .map(|t| ("/organizations/", t))
        })
        .or_else(|| tail("/users/", 1).map(|t| ("/user/", t)))
        .or_else(|| {
            let (id, t) = path.strip_prefix("/user/")?.split_once('/')?;
            decimal(id).then_some(("/user/", t))
        })
}

fn decimal(raw: &str) -> bool {
    let mut bytes = raw.bytes();
    let mut any = false;
    while let Some(b) = bytes.next() {
        let digit = match b {
            b'%' => bytes.next() == Some(b'3') && bytes.next().is_some_and(|d| d.is_ascii_digit()),
            _ => b.is_ascii_digit(),
        };
        if !digit {
            return false;
        }
        any = true;
    }
    any
}

fn builtin_account(request: &str) -> bool {
    request
        .strip_prefix("/users/")
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(login, _)| {
            percent_encoding::percent_decode_str(login)
                .decode_utf8()
                .ok()
        })
        .is_some_and(|login| {
            ["github", "web-flow"]
                .iter()
                .any(|builtin| login.eq_ignore_ascii_case(builtin))
        })
}

fn link_errors(x: &Exchange<'_>, id: &str) -> Vec<String> {
    let request = api_path(x.path);
    let mut errors = Vec::new();
    for part in header(x.headers, "link")
        .split(", ")
        .filter(|p| !p.is_empty())
    {
        let url = part
            .split_once('>')
            .and_then(|(url, _)| url.strip_prefix('<'))
            .unwrap_or(part);
        let target = url
            .split_once("://")
            .and_then(|(_, rest)| rest.find('/').map(|i| &rest[i..]))
            .unwrap_or("");
        let variables = |v: &str| {
            v.split(',').all(|name| {
                !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        };
        let first = part.ends_with(r#"; rel="first""#);
        let path = match target.split_once("{?") {
            Some((path, rest)) if first && rest.strip_suffix('}').is_some_and(variables) => path,
            _ => target.split('?').next().unwrap_or(""),
        };
        let target = api_path(path);
        let github_form = match by_id_form(request) {
            Some((alias, tail)) => {
                target
                    .strip_prefix(alias)
                    .and_then(|rest| rest.split_once('/'))
                    .is_some_and(|(n, t)| {
                        !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && t == tail
                    })
                    || (builtin_account(request) && target == request)
            }
            None => target == request,
        };
        if !github_form {
            errors.push(format!(
                "{id}: the Link URL {url} is not the form GitHub uses for {request}"
            ));
        }
    }
    errors
}

fn segments_eq(path: &str, template: &str) -> bool {
    let p: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let t: Vec<&str> = template.trim_start_matches('/').split('/').collect();
    p.len() == t.len()
        && p.iter()
            .zip(&t)
            .all(|(p, t)| t.starts_with('{') && !p.is_empty() || p == t)
}

fn check_operation(
    x: &Exchange<'_>,
    op: Operation,
    registered: &dyn Fn(&str) -> bool,
) -> Result<u16, Vec<String>> {
    let mut errors = Vec::new();
    let bare = matches!(x.status, 304 | 412) && x.request_headers.contains_key("authorization");
    for name in EVERY_ANSWER {
        if header(x.headers, name).is_empty() && !(bare && name == "x-github-media-type") {
            errors.push(format!("{}: no {name} header", op.id));
        }
    }
    if bare {
        for name in BARE_ON_LIVE_GITHUB {
            if x.headers.contains_key(name) {
                errors.push(format!(
                    "{}: {name} on an authenticated {}",
                    op.id, x.status
                ));
            }
        }
    }
    if let Some(error) = version_error(x, op.id) {
        errors.push(error);
    }
    if header(x.headers, "x-ratelimit-remaining") == "0" {
        errors.push(format!("{}: x-ratelimit-remaining is 0", op.id));
    }
    errors.extend(link_errors(x, op.id));
    let unsupported = unsupported_accept(op.id, &joined_header(x.request_headers, "accept"));
    let signed = x.request_headers.contains_key("authorization");
    let sign_in_first = !signed && needs_sign_in(x.method, &op);
    let refused_before = x.status == 401 && (signed || sign_in_first);
    let refused_body = x.status == 415 && refused_content_type(op.id, x.request_headers);
    if x.status == 415 && !unsupported && !refused_body {
        errors.push(format!("{}: 415 to an Accept that GitHub serves", op.id));
    } else if x.status == 415 && sign_in_first && !refused_body {
        errors.push(format!(
            "{}: 415 where GitHub first asks an anonymous caller to sign in",
            op.id
        ));
    } else if unsupported && x.status != 415 && !refused_before {
        errors.push(format!(
            "{}: {} where GitHub answers 415 to that Accept",
            op.id, x.status
        ));
    }
    let doc = &OPENAPI.doc;
    let responses = op.op.get("responses");
    let documented = documented_response(x, op.op, responses).map(|r| resolve(doc, r));
    match documented {
        Some(response) => {
            errors.extend(documented_answer(x, op.id, response));
            if PROSE_REDIRECTS.contains(&x.status) {
                if response.pointer("/headers/Location").is_none() {
                    errors.extend(redirect_location(x, op.id));
                }
                if response.get("content").is_some() {
                    errors.extend(redirect_body(x, op.id));
                }
            }
        }
        None if x.status == 501 => {
            if registered(op.id) {
                errors.push(format!("{}: 501 for a registered operation", op.id));
            }
            errors.extend(error_body(x, op.id));
        }
        None if PROSE_STATUSES.contains(&x.status) => {
            if x.status == 304 {
                errors.extend(not_modified(x, op.id));
            } else {
                errors.extend(error_body(x, op.id));
            }
        }
        None if x.status == 412 => errors.extend(precondition_failed(x, op.id)),
        None if client_undescribed(op.id, x.status) => errors.extend(error_body(x, op.id)),
        None if PROSE_REDIRECTS.contains(&x.status) => errors.extend(redirect(x, op.id)),
        None => errors.push(format!(
            "{}: {} is neither documented for the operation nor by the docs prose",
            op.id, x.status
        )),
    }
    if errors.is_empty() {
        Ok(x.status)
    } else {
        Err(errors)
    }
}

fn documented_response<'v>(
    x: &Exchange<'_>,
    op: &'v Value,
    responses: Option<&'v Value>,
) -> Option<&'v Value> {
    let status = x.status.to_string();
    let version = x
        .request_headers
        .get("x-github-api-version")
        .and_then(|v| v.to_str().ok());
    let whole = |patch: &&Value| {
        patch.is_null() || patch.get("description").is_some() || patch.get("$ref").is_some()
    };
    let patched = op
        .get("x-github-breaking-changes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|change| {
            version.is_some() && change.get("version").and_then(Value::as_str) == version
        })
        .filter_map(|change| change.pointer("/patch/responses")?.get(&status))
        .find(whole);
    match patched {
        Some(patch) => Some(patch).filter(|p| !p.is_null()),
        None => responses.and_then(|r| r.get(&status)),
    }
}

static SIGNED_IN_READS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    let mut lines = include_str!("../../../docs/inventory/rest-permissions.tsv").lines();
    let header: Vec<&str> = lines.next().unwrap_or_default().split('\t').collect();
    let column = |name| header.iter().position(|h| *h == name);
    let (Some(public), Some(permissionless)) = (column("public_read"), column("permissionless"))
    else {
        return Vec::new();
    };
    lines
        .filter_map(|line| {
            let cells: Vec<&str> = line.split('\t').collect();
            let no = |at: usize| cells.get(at) == Some(&"no");
            (no(public) && no(permissionless)).then(|| cells[0])
        })
        .collect()
});

fn needs_sign_in(method: &str, op: &Operation) -> bool {
    let under = |root: &str| {
        op.template
            .strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    let jwt = op
        .op
        .get("description")
        .and_then(Value::as_str)
        .is_some_and(|d| d.contains("must use a [JWT]"));
    !matches!(method, "GET" | "HEAD")
        || (under("/user") && op.id != "users/get-by-id")
        || under("/app")
        || under("/installation")
        || jwt
        || SIGNED_IN_READS.contains(&op.id)
        || SIGNED_IN_ON_LIVE_GITHUB
            .iter()
            .any(|e| e.operation_id == op.id && !e.command.is_empty())
}

/// Reads that the table marks permissionless, where live GitHub still asks an anonymous caller
/// to sign in before it reads `Accept`.
const SIGNED_IN_ON_LIVE_GITHUB: [LiveEvidence; 2] = [
    LiveEvidence {
        operation_id: "gists/list-starred",
        status: 401,
        command: "curl -i -H 'Accept: image/png' https://api.github.com/gists/starred",
        date: "2026-12-02",
    },
    LiveEvidence {
        operation_id: "gists/check-is-starred",
        status: 401,
        command: "curl -i -H 'Accept: image/png' https://api.github.com/gists/6cad326836d38bd3a7ae/star",
        date: "2026-12-02",
    },
];

fn unsupported_accept(id: &str, asked: &str) -> bool {
    let served = |range: &str| {
        let is = |media: &str| range.eq_ignore_ascii_case(media);
        after_github(id, range).is_some()
            || ["application/json", "text/*", "application/*", "*/*"]
                .into_iter()
                .any(is)
            || id == "repos/get-release-asset" && is("application/octet-stream")
    };
    let ranges = || {
        accept_ranges(asked)
            .map(media_type)
            .filter(|r| !r.is_empty())
    };
    ranges().next().is_some() && !ranges().any(served)
}

fn version_error(x: &Exchange<'_>, id: &str) -> Option<String> {
    const SELECTED: &str = "x-github-api-version-selected";
    let requested = x.request_headers.get("x-github-api-version");
    let version = requested.map_or(Some("2022-11-28"), |v| v.to_str().ok());
    let selected = header(x.headers, SELECTED);
    match version {
        Some(version @ ("2022-11-28" | "2026-03-10")) if selected == version => None,
        Some(version @ ("2022-11-28" | "2026-03-10")) => Some(format!(
            "{id}: expected {SELECTED} {version}, got {selected:?}"
        )),
        _ if x.status == 400 && !x.headers.contains_key(SELECTED) => None,
        _ => Some(format!(
            "{id}: unsupported API version requires 400 without {SELECTED}"
        )),
    }
}

fn not_modified(x: &Exchange<'_>, id: &str) -> Vec<String> {
    let mut errors = Vec::new();
    if x.method != "GET" && x.method != "HEAD" {
        errors.push(format!("{id}: 304 for a {}", x.method));
    }
    if header(x.request_headers, "if-none-match").is_empty()
        && header(x.request_headers, "if-modified-since").is_empty()
    {
        errors.push(format!(
            "{id}: 304 for a request without If-None-Match or If-Modified-Since"
        ));
    }
    if !x.body.is_empty() {
        errors.push(format!("{id}: 304 with a body"));
    }
    errors
}

fn precondition_failed(x: &Exchange<'_>, id: &str) -> Vec<String> {
    let mut errors = Vec::new();
    if x.method != "GET" && x.method != "HEAD" {
        errors.push(format!("{id}: 412 for a {}", x.method));
    }
    if !x.request_headers.contains_key("if-match")
        && !x.request_headers.contains_key("if-unmodified-since")
    {
        errors.push(format!(
            "{id}: 412 for a request without If-Match or If-Unmodified-Since"
        ));
    }
    if header(x.request_headers, "authorization").is_empty() {
        errors.push(format!("{id}: 412 for an anonymous read"));
    }
    if !x.body.is_empty() {
        errors.push(format!("{id}: 412 with a body"));
    }
    errors
}

fn versioned_schema(
    x: &Exchange<'_>,
    id: &str,
    schema: &Value,
    body: &Value,
) -> Result<(), Vec<String>> {
    let asked = (
        header(x.request_headers, "x-github-api-version"),
        x.request_headers.contains_key("authorization"),
    );
    openapi_schema(id, x.status, &at_api_version(id, asked, schema), body)
}

fn documented_answer(x: &Exchange<'_>, id: &str, response: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    if response.pointer("/headers/Location").is_some() && header(x.headers, "location").is_empty() {
        errors.push(format!("{id} {}: no Location header", x.status));
    }
    if x.status == 304 {
        errors.extend(not_modified(x, id));
        return errors;
    }
    let asked = joined_header(x.request_headers, "accept");
    let asked = asked.as_str();
    let answered = header(x.headers, "content-type");
    let content = response.get("content").and_then(Value::as_object);
    let media = listed_media(x, (id, content), asked, &mut errors);
    if x.body.is_empty() && is_json(media) && live_empty_body(id, x.status).is_some() {
        return errors;
    }
    let names_raw = accept_ranges(asked).any(|range| names_form(id, media_type(range), "raw"));
    let content_success = id == "repos/get-content" && x.status == 200;
    let form = x.status == 200
        && FORMS
            .into_iter()
            .any(|form| names_form(id, media, form) && serves(id, x.status, content, media));
    let is_json = !form && is_json(media);
    let schema_type = schema_type(
        x.status,
        content_success && accepts_object(id, asked),
        media,
    );
    match content {
        None if x.status >= 400 => errors.extend(error_body(x, id)),
        None => {
            if !x.body.is_empty() {
                errors.push(format!(
                    "{id} {}: a body where the docs give none",
                    x.status
                ));
            }
        }
        Some(content) if x.status >= 400 && !content.contains_key(media) => {
            errors.push(format!(
                "{id} {}: an error answered as {answered:?}",
                x.status
            ));
            errors.extend(error_body_with(x, id, false));
        }
        Some(content) if is_json => match content.get(
            asked_json_variant(id, x.request_headers, content)
                .filter(|_| x.status < 400)
                .unwrap_or(schema_type),
        ) {
            Some(_) if json_refused(id, x.status, asked, content, x.body) => {
                errors.push(format!(
                    "{id} {}: JSON answered to Accept {asked:?}",
                    x.status
                ));
            }
            Some(_) if x.method == "HEAD" => {}
            Some(media) => match serde_json::from_slice::<Value>(x.body) {
                Ok(body) => {
                    let error_in_place_of_empty = live_empty_object(id, x.status)
                        && !body.as_object().is_some_and(serde_json::Map::is_empty);
                    if let Some(schema) = media.get("schema")
                        && !error_in_place_of_empty
                        && let Err(e) = versioned_schema(x, id, schema, &body)
                    {
                        errors.extend(e.into_iter().map(|e| format!("{id} {}: {e}", x.status)));
                    }
                    if x.status >= 400 {
                        errors.extend(error_body_with(x, id, true));
                    }
                }
                Err(e) => errors.push(format!("{id} {}: the body is not JSON: {e}", x.status)),
            },
            None => errors.push(format!("{id} {}: JSON where the docs give none", x.status)),
        },
        Some(content) => {
            let named = accept_ranges(asked)
                .map(media_type)
                .any(|a| same_media(id, a, media));
            let ok = x.status == 200;
            let raw_by_content = ok
                && names_raw
                && RAW_BY_CONTENT
                    .iter()
                    .any(|(op, m)| *op == id && m.contains(&media));
            let documented = (content.keys().any(|k| same_media(id, k, media))
                && (content.len() == 1 || named))
                || raw_by_content;
            let custom = ok && named && undocumented_form(id, media);
            if (form || raw_by_content)
                && any_first(asked)
                && content.contains_key("application/json")
            {
                errors.push(format!(
                    "{id} {}: {answered:?} answered to Accept {asked:?}, where */* ranks first",
                    x.status
                ));
            } else if !documented && !custom {
                errors.push(format!(
                    "{id} {}: {answered:?} answered to Accept {asked:?}",
                    x.status
                ));
            }
        }
    }
    errors
}

/// Whether the operation refuses the `Content-Type` of the request with `415`: live
/// `POST /markdown/raw` answered `415` to `application/json`, `text/html` and
/// `application/octet-stream`, and rendered `text/plain` and `text/x-markdown` (2026-12-01).
fn refused_content_type(id: &str, request: &HeaderMap) -> bool {
    let sent = media_type(header(request, "content-type"));
    id == "markdown/render-raw"
        && !["text/plain", "text/x-markdown"]
            .iter()
            .any(|served| sent.eq_ignore_ascii_case(served))
}

fn listed_media<'a>(
    x: &Exchange<'a>,
    (id, content): (&str, Option<&serde_json::Map<String, Value>>),
    asked: &str,
    errors: &mut Vec<String>,
) -> &'a str {
    let answered = header(x.headers, "content-type");
    let media = media_type(answered);
    if !media.contains(',') {
        return media;
    }
    let listed: Vec<_> = media.split(',').map(str::trim).collect();
    let mut sorted = listed.clone();
    let mut ranges: Vec<_> = accept_ranges(asked)
        .map(media_type)
        .filter(|r| !r.is_empty())
        .collect();
    sorted.sort_unstable();
    ranges.sort_unstable();
    if sorted != ranges {
        errors.push(format!(
            "{id} {}: {answered:?} does not list the ranges of Accept {asked:?}",
            x.status
        ));
    }
    FORMS
        .into_iter()
        .find_map(|form| {
            listed
                .iter()
                .find(|m| names_form(id, m, form) && serves(id, x.status, content, m))
        })
        .copied()
        .unwrap_or(media)
}

fn any_first(asked: &str) -> bool {
    hubdouble_rest::ranked(asked)
        .next()
        .is_some_and(|r| r.media == "*/*")
}

fn asked_json_variant<'c>(
    id: &str,
    request_headers: &HeaderMap,
    content: &'c serde_json::Map<String, Value>,
) -> Option<&'c str> {
    let vnd = hubdouble_rest::Vnd::of(id);
    let params = |accept| {
        hubdouble_rest::GithubMedia::of(accept, vnd).map(hubdouble_rest::GithubMedia::params)
    };
    let asked = hubdouble_rest::accept_header(request_headers)?;
    let asked_for: Vec<&str> = params(&asked)?.collect();
    content.keys().map(String::as_str).find(|documented| {
        is_json(documented)
            && params(documented)
                .is_some_and(|mut wanted| wanted.any(|name| asked_for.contains(&name)))
    })
}

fn accepts_object(id: &str, asked: &str) -> bool {
    !any_first(asked)
        && accept_ranges(asked).any(|range| {
            matches!(
                github_media_variant(id, media_type(range)),
                Some("object" | "object+json")
            )
        })
}

fn schema_type(status: u16, object: bool, media: &str) -> &str {
    if object {
        "application/vnd.github.object"
    } else if status >= 400 {
        media
    } else {
        "application/json"
    }
}

fn same_media(id: &str, a: &str, b: &str) -> bool {
    a == b
        || github_media_variant(id, a).is_some_and(|v| Some(v) == github_media_variant(id, b))
        || FORMS
            .into_iter()
            .any(|form| names_form(id, a, form) && names_form(id, b, form))
}

fn json_refused(
    id: &str,
    status: u16,
    asked: &str,
    content: &serde_json::Map<String, Value>,
    body: &[u8],
) -> bool {
    let ranges = || {
        accept_ranges(asked)
            .map(media_type)
            .filter(|r| !r.is_empty())
    };
    let directory = id == "repos/get-content"
        && !serde_json::from_slice::<Value>(body).is_ok_and(|body| body["type"] == "file");
    let form = |r: &str| {
        FORMS.into_iter().any(|form| names_form(id, r, form))
            && serves(id, status, Some(content), r)
    };
    !directory && !any_first(asked) && ranges().any(form)
}

fn serves(
    id: &str,
    status: u16,
    content: Option<&serde_json::Map<String, Value>>,
    range: &str,
) -> bool {
    content
        .into_iter()
        .flat_map(serde_json::Map::keys)
        .any(|k| !is_json(k) && same_media(id, k, range))
        || status == 200
            && (undocumented_form(id, range)
                || names_form(id, range, "raw") && RAW_BY_CONTENT.iter().any(|(op, _)| *op == id))
}

fn undocumented_form(id: &str, media: &str) -> bool {
    UNDOCUMENTED_FORMS
        .iter()
        .any(|(op, forms)| *op == id && forms.iter().any(|form| names_form(id, media, form)))
}

fn names_form(id: &str, media: &str, form: &str) -> bool {
    github_media_variant(id, media).is_some_and(|variant| {
        variant
            .split('+')
            .next()
            .unwrap_or_default()
            .split('.')
            .any(|name| name == form)
    })
}

fn json_media_error(x: &Exchange<'_>, id: &str) -> Option<String> {
    let answered = header(x.headers, "content-type");
    (media_type(answered) != "application/json")
        .then(|| format!("{id} {}: answered as {answered:?}, not JSON", x.status))
}

fn error_body(x: &Exchange<'_>, id: &str) -> Vec<String> {
    let mut errors: Vec<String> = json_media_error(x, id).into_iter().collect();
    errors.extend(error_body_with(x, id, false));
    errors
}

fn error_body_with(x: &Exchange<'_>, id: &str, schema_checked: bool) -> Vec<String> {
    if x.method == "HEAD" {
        return Vec::new();
    }
    let s = x.status;
    let body: Value = match serde_json::from_slice(x.body) {
        Ok(b) => b,
        Err(e) => return vec![format!("{id} {s}: the error body is not JSON: {e}")],
    };
    if body.as_object().is_some_and(serde_json::Map::is_empty) && live_empty_object(id, s) {
        return Vec::new();
    }
    let mut errors = Vec::new();
    for field in ["message", "documentation_url"] {
        if field == "documentation_url" && body.get(field).is_none() && live_without_docs(id, s) {
            continue;
        }
        if !body.get(field).is_some_and(Value::is_string) {
            errors.push(format!("{id} {s}: no {field} in the error body"));
        }
    }
    if body.get("status").and_then(Value::as_str) != Some(s.to_string().as_str()) {
        errors.push(format!("{id} {s}: the error body's status is not \"{s}\""));
    }
    if let Some(items) = body.get("errors").and_then(Value::as_array) {
        for (i, item) in items.iter().enumerate() {
            if schema_checked && item.is_string() {
                continue;
            }
            let code = item.get("code").and_then(Value::as_str);
            let mut need = vec!["resource", "code"];
            if code != Some("custom") {
                need.push("field");
            }
            for field in need {
                if !item.get(field).is_some_and(Value::is_string) {
                    errors.push(format!("{id} {s}: errors[{i}] has no {field}"));
                }
            }
        }
    }
    errors
}

fn redirect(x: &Exchange<'_>, id: &str) -> Vec<String> {
    let mut errors: Vec<String> = redirect_location(x, id).into_iter().collect();
    errors.extend(redirect_body(x, id));
    errors
}

fn redirect_location(x: &Exchange<'_>, id: &str) -> Option<String> {
    header(x.headers, "location")
        .is_empty()
        .then(|| format!("{id} {}: a redirect without Location", x.status))
}

fn redirect_body(x: &Exchange<'_>, id: &str) -> Vec<String> {
    let s = x.status;
    let location = header(x.headers, "location");
    let mut errors: Vec<String> = json_media_error(x, id).into_iter().collect();
    if x.method == "HEAD" {
        return errors;
    }
    match serde_json::from_slice::<Value>(x.body) {
        Ok(body) => {
            for missing in has(&body, &["message", "documentation_url"]) {
                errors.push(format!("{id} {s}: {missing}"));
            }
            if body.get("url").and_then(Value::as_str) != Some(location) {
                errors.push(format!("{id} {s}: the body's url is not the Location"));
            }
        }
        Err(e) => errors.push(format!("{id} {s}: the redirect body is not JSON: {e}")),
    }
    errors
}

fn obj(x: &Exchange<'_>) -> Result<Value, Vec<String>> {
    if is_json(media_type(header(x.headers, "content-type"))) {
        serde_json::from_slice::<Value>(x.body).map_err(|e| vec![format!("not JSON: {e}")])
    } else {
        let text = String::from_utf8_lossy(x.body);
        let map: serde_json::Map<String, Value> = text
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_owned(), Value::String(v.to_owned())))
            .collect();
        Ok(Value::Object(map))
    }
}

fn has(body: &Value, fields: &[&str]) -> Vec<String> {
    fields
        .iter()
        .filter(|f| body.get(**f).is_none_or(Value::is_null))
        .map(|f| format!("no {f}"))
        .collect()
}

fn outside_the_bundle(x: &Exchange<'_>, path: &str) -> Option<Result<Checked, Vec<String>>> {
    let route = |template: &str| format!("{} {template}", x.method);
    let sso_org_id = path
        .strip_prefix("/organizations/")
        .and_then(|rest| rest.strip_suffix("/sso"))
        .filter(|id| !id.contains('/'));
    let (route, errors) = if path == "/graphql" || x.path == "/api/graphql" {
        (route("/graphql"), Vec::new())
    } else if x.path.starts_with("/_blobs/") {
        (route("/_blobs/{id}"), blob(x))
    } else if before_the_api(x.path) {
        (route(x.path), Vec::new())
    } else if path.starts_with("/_actions/") {
        (route(path), actions(x, path))
    } else if path.starts_with("/login/") {
        (route(path), login(x, path))
    } else if path.starts_with("/orgs/") && path.ends_with("/sso") && segments(path) == 3
        || sso_org_id.is_some()
    {
        let mut errors =
            if (300..400).contains(&x.status) && header(x.headers, "location").is_empty() {
                vec!["an SSO redirect without Location".to_owned()]
            } else {
                Vec::new()
            };
        if sso_org_id.is_some_and(|id| by_id(id, false).is_none()) && x.status < 400 {
            errors.push(format!("{} at a by-ID path the server refuses", x.status));
        }
        (route("/orgs/{org}/sso"), errors)
    } else {
        return None;
    };
    Some(if errors.is_empty() {
        Ok(Checked {
            route,
            status: x.status,
        })
    } else {
        Err(errors
            .into_iter()
            .map(|e| format!("{route}: {e}"))
            .collect())
    })
}

fn segments(path: &str) -> usize {
    path.trim_start_matches('/').split('/').count()
}

fn blob(x: &Exchange<'_>) -> Vec<String> {
    let mut errors = Vec::new();
    match x.status {
        200 if header(x.headers, "content-length").is_empty() => {
            errors.push("no Content-Length".to_owned());
        }
        206 if header(x.headers, "content-range").is_empty() => {
            errors.push("a 206 without Content-Range".to_owned());
        }
        403 if header(x.headers, "x-ms-error-code") != "AuthenticationFailed"
            || header(x.headers, "content-type") != "application/xml" =>
        {
            errors.push("a 403 that is not the storage's AuthenticationFailed".to_owned());
        }
        618 if x.method != "HEAD"
            && !String::from_utf8_lossy(x.body).contains("<p>Varnish cache server</p>") =>
        {
            errors.push("a 618 that is not the release asset CDN's jwt refusal".to_owned());
        }
        200 | 206 | 403 | 404 | 416 | 618 => {}
        s => errors.push(format!("status {s}")),
    }
    errors
}

fn actions(x: &Exchange<'_>, path: &str) -> Vec<String> {
    if x.status != 200 || x.method == "HEAD" {
        return Vec::new();
    }
    let body = match obj(x) {
        Ok(b) => b,
        Err(e) => return e,
    };
    if path.ends_with("/.well-known/openid-configuration") {
        has(
            &body,
            &[
                "issuer",
                "jwks_uri",
                "response_types_supported",
                "subject_types_supported",
                "id_token_signing_alg_values_supported",
            ],
        )
    } else if path.ends_with("/.well-known/jwks") {
        match body.get("keys").and_then(Value::as_array) {
            Some(keys) => keys
                .iter()
                .flat_map(|k| has(k, &["kty", "kid", "n", "e"]))
                .collect(),
            None => vec!["no keys".to_owned()],
        }
    } else if path == "/_actions/token" {
        has(&body, &["value"])
    } else {
        Vec::new()
    }
}

fn login(x: &Exchange<'_>, path: &str) -> Vec<String> {
    match (path, x.status) {
        ("/login/oauth/authorize" | "/login/device", 302) => {
            if header(x.headers, "location").is_empty() {
                vec!["a redirect without Location".to_owned()]
            } else {
                Vec::new()
            }
        }
        ("/login/oauth/access_token", 200) => match obj(x) {
            Ok(body) if body.get("error").is_some() => has(&body, &["error"]),
            Ok(body) => has(&body, &["access_token", "token_type", "scope"]),
            Err(e) => e,
        },
        ("/login/device/code", 200) => match obj(x) {
            Ok(body) if body.get("error").is_some() => has(&body, &["error"]),
            Ok(body) => has(
                &body,
                &[
                    "device_code",
                    "user_code",
                    "verification_uri",
                    "expires_in",
                    "interval",
                ],
            ),
            Err(e) => e,
        },
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(method: &str, path: &str) -> Option<&'static str> {
        resolve_operation(method, path).map(|o| o.id)
    }

    #[test]
    fn the_description_alone_resolves_github_routes() {
        assert_eq!(
            id("GET", "/repos/o/r/issues/comments/7"),
            Some("issues/get-comment")
        );
        assert_eq!(
            id("GET", "/repos/o/r/issues/comments/events"),
            Some("issues/get-comment")
        );
        assert_eq!(
            id("GET", "/repos/o/r/issues/7/events"),
            Some("issues/list-events")
        );
        assert_eq!(
            id("GET", "/repos/o/r/commits/feat/a/status"),
            Some("repos/get-combined-status-for-ref")
        );
        assert_eq!(
            id("GET", "/repos/o/r/commits/feat/a"),
            Some("repos/get-commit")
        );
        assert_eq!(
            id("GET", "/repos/o/r/commits/abc/pulls"),
            Some("repos/list-pull-requests-associated-with-commit")
        );
        assert_eq!(
            id("GET", "/repos/o/r/branches/feature%2Fprotection"),
            Some("repos/get-branch")
        );
        assert_eq!(
            id("GET", "/repos/o/r/branches/main/protection"),
            Some("repos/get-branch-protection")
        );
        assert_eq!(
            id("GET", "/repos/o/r/git/ref/heads/feat/a"),
            Some("git/get-ref")
        );
        assert_eq!(
            id("GET", "/repos/o/r/contents/docs/a.md"),
            Some("repos/get-content")
        );
        assert_eq!(id("GET", "/repos/o/r/contents/"), Some("repos/get-content"));
        assert_eq!(
            id("GET", "/repos/o/r/git/matching-refs/tags/v/"),
            Some("git/list-matching-refs")
        );
        assert_eq!(id("GET", "/repos/o/r/git/matching-refs//v"), None);
        assert_eq!(id("DELETE", "/repos/o/r/issues"), None);
        assert_eq!(id("GET", "/repos/o/r/nope"), None);
        assert_eq!(id("GET", "/repos/o/r/issues/"), None);
    }

    fn exchange<'a>(
        method: &'a str,
        path: &'a str,
        status: u16,
        headers: &'a HeaderMap,
        body: &'a [u8],
    ) -> Exchange<'a> {
        static EMPTY: LazyLock<HeaderMap> = LazyLock::new(HeaderMap::new);
        Exchange {
            method,
            path,
            query: "",
            request_headers: &EMPTY,
            request_body: b"",
            status,
            headers,
            body,
        }
    }

    fn github_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        for (n, v) in [
            ("x-github-request-id", "0000:0001:000001:000001:00000000"),
            ("x-github-media-type", "github.v3; format=json"),
            ("x-github-api-version-selected", "2022-11-28"),
            ("x-ratelimit-limit", "5000"),
            ("x-ratelimit-remaining", "4999"),
            ("x-ratelimit-reset", "1"),
            ("x-ratelimit-used", "1"),
            ("x-ratelimit-resource", "core"),
            ("content-type", "application/json; charset=utf-8"),
        ] {
            h.insert(n, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn statuses_come_from_the_operation_or_the_prose() {
        let h = github_headers();
        let not_found = br#"{"message":"Not Found","documentation_url":"https://docs.github.com/rest","status":"404"}"#;
        let yes = |_: &str| true;
        let no = |_: &str| false;
        assert!(
            check(
                &exchange("GET", "/repos/o/r/git/ref/heads/x", 404, &h, not_found),
                &yes
            )
            .is_ok()
        );
        assert!(
            check(
                &exchange("GET", "/repos/o/r/actions/runs/1", 404, &h, not_found),
                &yes
            )
            .is_ok()
        );
        let teapot = br#"{"message":"x","documentation_url":"d","status":"418"}"#;
        assert!(
            check(
                &exchange("GET", "/repos/o/r/actions/runs/1", 418, &h, teapot),
                &yes
            )
            .is_err()
        );
        let ni = br#"{"message":"x","documentation_url":"d","status":"501"}"#;
        assert!(check(&exchange("GET", "/zen", 501, &h, ni), &no).is_ok());
        assert!(check(&exchange("GET", "/zen", 501, &h, ni), &yes).is_err());
        let bare = br#"{"message":"Not Found"}"#;
        assert!(
            check(
                &exchange("GET", "/repos/o/r/actions/runs/1", 404, &h, bare),
                &yes
            )
            .is_err()
        );
        let field_less = br#"{"message":"Validation Failed","documentation_url":"d","status":"422","errors":[{"resource":"Issue","code":"missing_field"}]}"#;
        assert!(
            check(
                &exchange("POST", "/repos/o/r/issues", 422, &h, field_less),
                &yes
            )
            .is_err()
        );
    }

    #[test]
    fn only_a_live_evidence_key_takes_an_empty_error_body() {
        let h = github_headers();
        let yes = |_: &str| true;
        let empty_500 = |path| check(&exchange("GET", path, 500, &h, b""), &yes);
        assert!(empty_500("/repos/o/r/commits").is_ok());
        assert!(empty_500("/repos/o/r/commits/main").is_err());
        assert!(empty_500("/repos/o/r/pulls/1").is_err());
        assert!(check(&exchange("GET", "/repos/o/r/commits", 404, &h, b""), &yes).is_err());
        assert!(
            check(
                &exchange("GET", "/repos/o/r/commits", 500, &h, b"oops"),
                &yes
            )
            .is_err()
        );
        for e in EMPTY_BODY_ON_LIVE_GITHUB {
            assert!(e.command.starts_with("gh api") && !e.date.is_empty());
        }
    }

    #[test]
    fn only_a_live_evidence_key_takes_an_empty_object_as_its_error_body() {
        let h = github_headers();
        let yes = |_: &str| true;
        let empty = |path| check(&exchange("GET", path, 404, &h, b"{}"), &yes);
        assert!(empty("/gists/abc/star").is_ok());
        assert!(empty("/gists/abc").is_err());
        let error = br#"{"message":"Not Found","documentation_url":"https://docs.github.com/rest","status":"404"}"#;
        let missing = check(&exchange("GET", "/gists/abc/star", 404, &h, error), &yes);
        assert!(missing.is_ok());
        let half = br#"{"message":"Not Found"}"#;
        assert!(check(&exchange("GET", "/gists/abc/star", 404, &h, half), &yes).is_err());
        for e in EMPTY_OBJECT_ON_LIVE_GITHUB {
            assert!(e.command.starts_with("gh api") && !e.date.is_empty());
        }
    }

    #[test]
    fn only_a_live_evidence_key_leaves_out_the_documentation_url() {
        let h = github_headers();
        let yes = |_: &str| true;
        let body =
            br#"{"message":"Validation Failed","errors":"Validation failed: x","status":"422"}"#;
        let post = |path| check(&exchange("POST", path, 422, &h, body), &yes);
        assert!(post("/repos/o/r/statuses/abc").is_ok());
        assert!(post("/repos/o/r/issues").is_err());
        for e in NO_DOCS_ON_LIVE_GITHUB {
            assert!(e.command.starts_with("gh api") && !e.date.is_empty());
        }
    }

    #[test]
    fn only_a_client_evidence_key_answers_a_status_the_description_leaves_out() {
        let h = github_headers();
        let yes = |_: &str| true;
        let body = br#"{"message":"Already exists","documentation_url":"https://docs.github.com/rest","status":"409"}"#;
        let post = |path| check(&exchange("POST", path, 409, &h, body), &yes);
        assert!(post("/repos/o/r/actions/variables").is_ok());
        assert!(post("/repos/o/r/labels").is_err());
        for e in UNDESCRIBED_BY_CLIENT_EVIDENCE {
            assert!(e.command.starts_with("gh api") && !e.date.is_empty());
        }
    }

    #[test]
    fn a_body_must_match_its_schema_and_every_answer_carries_githubs_headers() {
        let h = github_headers();
        let yes = |_: &str| true;
        let ok = check(&exchange("GET", "/repos/o/r/labels", 200, &h, b"[]"), &yes);
        assert_eq!(
            ok,
            Ok(Checked {
                route: "GET /repos/{owner}/{repo}/labels".to_owned(),
                status: 200
            })
        );
        assert!(check(&exchange("GET", "/repos/o/r/labels", 200, &h, b"{}"), &yes).is_err());
        let mut bare = h.clone();
        bare.remove("x-github-request-id");
        assert!(
            check(
                &exchange("GET", "/repos/o/r/labels", 200, &bare, b"[]"),
                &yes
            )
            .is_err()
        );
        let created = check(
            &exchange("POST", "/repos/o/r/labels", 201, &h, br"{}"),
            &yes,
        );
        let errors = created.unwrap_err();
        assert!(errors.iter().any(|e| e.contains("Location")), "{errors:?}");
        let empty = HeaderMap::new();
        let unknown = exchange("GET", "/repos/o/r/nope", 404, &empty, b"");
        assert!(check(&unknown, &yes).is_err());
    }

    #[test]
    fn an_answer_has_the_selected_rest_api_version() {
        let mut headers = github_headers();
        let yes = |_: &str| true;
        headers.remove("x-github-api-version-selected");
        let missing = exchange("GET", "/repos/o/r/labels", 200, &headers, b"[]");
        assert!(check(&missing, &yes).is_err());
        headers.insert(
            "x-github-api-version-selected",
            "2022-11-28".parse().unwrap(),
        );
        let request_headers = HeaderMap::from_iter([(
            http::HeaderName::from_static("x-github-api-version"),
            "2026-03-10".parse().unwrap(),
        )]);
        let wrong = Exchange {
            request_headers: &request_headers,
            ..exchange("GET", "/repos/o/r/labels", 200, &headers, b"[]")
        };
        assert!(check(&wrong, &yes).is_err());
        headers.insert(
            "x-github-api-version-selected",
            "2026-03-10".parse().unwrap(),
        );
        let right = Exchange {
            request_headers: &request_headers,
            ..exchange("GET", "/repos/o/r/labels", 200, &headers, b"[]")
        };
        assert!(check(&right, &yes).is_ok());
    }

    #[test]
    fn a_status_follows_the_breaking_changes_of_the_requested_api_version() {
        // Given the uninstall, whose description answers 204 and, from 2026-03-10, 202 instead
        let yes = |_: &str| true;
        let older = HeaderMap::new();
        let newer = HeaderMap::from_iter([(
            http::HeaderName::from_static("x-github-api-version"),
            "2026-03-10".parse().unwrap(),
        )]);
        for (request_headers, selected, status, passes) in [
            (&newer, "2026-03-10", 202, true),
            (&newer, "2026-03-10", 204, false),
            (&older, "2022-11-28", 204, true),
            (&older, "2022-11-28", 202, false),
        ] {
            // When the version answers the status
            let mut headers = github_headers();
            headers.remove("content-type");
            headers.insert("x-github-api-version-selected", selected.parse().unwrap());
            let x = Exchange {
                request_headers,
                ..exchange("DELETE", "/app/installations/1", status, &headers, b"")
            };

            // Then only the status that the version documents passes
            assert_eq!(check(&x, &yes).is_ok(), passes, "{selected} {status}");
        }
    }

    #[test]
    fn a_patch_that_edits_part_of_a_response_leaves_the_status_as_written() {
        // Given a list of attestations, whose 2026-03-10 patch only drops one property of the
        // 200 schema, answered with an empty list
        let yes = |_: &str| true;
        let newer = HeaderMap::from_iter([(
            http::HeaderName::from_static("x-github-api-version"),
            "2026-03-10".parse().unwrap(),
        )]);
        let mut headers = github_headers();
        headers.insert(
            "x-github-api-version-selected",
            "2026-03-10".parse().unwrap(),
        );

        // When the newer version answers it
        let x = Exchange {
            request_headers: &newer,
            ..exchange(
                "GET",
                "/orgs/o/attestations/sha256:0",
                200,
                &headers,
                br#"{"attestations":[]}"#,
            )
        };

        // Then the answer is checked against the 200 of the description, which refuses a
        // property of the wrong type
        assert!(check(&x, &yes).is_ok(), "{:?}", check(&x, &yes));
        let wrong = Exchange {
            request_headers: &newer,
            ..exchange(
                "GET",
                "/orgs/o/attestations/sha256:0",
                200,
                &headers,
                br#"{"attestations":[{"repository_id":"wrong"}]}"#,
            )
        };
        assert!(check(&wrong, &yes).is_err());
    }

    #[test]
    fn a_412_answers_only_an_authenticated_read_with_a_failed_precondition() {
        // Given a 412 with an empty body to a read with If-Match, with and without a token, and
        // with an empty If-Match, which live GitHub answers 412 (2026-11-25)
        let yes = |_: &str| true;
        let mut headers = github_headers();
        headers.remove("x-github-media-type");
        let if_match = (http::header::IF_MATCH, "\"x\"".parse().unwrap());
        let empty = (http::header::IF_MATCH, "".parse().unwrap());
        let token = (http::header::AUTHORIZATION, "token t".parse().unwrap());
        let authenticated = HeaderMap::from_iter([if_match.clone(), token.clone()]);
        let empty = HeaderMap::from_iter([empty, token.clone()]);
        let anonymous = HeaderMap::from_iter([if_match]);
        let unconditional = HeaderMap::from_iter([token]);
        let answer = |request_headers| Exchange {
            request_headers,
            ..exchange("GET", "/repos/o/r/labels", 412, &headers, b"")
        };
        // When each is checked
        // Then GitHub answers an authenticated read with the header so, and no other request
        assert!(check(&answer(&authenticated), &yes).is_ok());
        assert!(check(&answer(&empty), &yes).is_ok());
        assert!(check(&answer(&anonymous), &yes).is_err());
        assert!(check(&answer(&unconditional), &yes).is_err());
    }

    #[test]
    fn an_authenticated_304_or_412_has_no_media_type_scopes_or_link() {
        // Given an authenticated conditional read, as live GitHub answered it on 2026-11-25
        let yes = |_: &str| true;
        let request_headers = HeaderMap::from_iter([
            (http::header::IF_MATCH, "\"x\"".parse().unwrap()),
            (http::header::IF_NONE_MATCH, "\"x\"".parse().unwrap()),
            (http::header::AUTHORIZATION, "token t".parse().unwrap()),
        ]);
        for status in [304, 412] {
            let mut bare = github_headers();
            bare.remove("x-github-media-type");
            // When the answer has none of the four headers, or one of them
            let without = Exchange {
                request_headers: &request_headers,
                ..exchange("GET", "/repos/o/r/labels", status, &bare, b"")
            };
            // Then only the answer without them passes
            assert!(check(&without, &yes).is_ok(), "{status}");
            for (name, value) in [
                ("x-github-media-type", "github.v3; format=json"),
                ("x-oauth-scopes", "repo"),
                ("x-accepted-oauth-scopes", "repo"),
                (
                    "link",
                    r#"<https://api.github.com/repositories/212613049/labels?per_page=1&page=2>; rel="next""#,
                ),
            ] {
                let mut with = bare.clone();
                with.insert(name, value.parse().unwrap());
                let answer = Exchange {
                    request_headers: &request_headers,
                    ..exchange("GET", "/repos/o/r/labels", status, &with, b"")
                };
                assert!(check(&answer, &yes).is_err(), "{status} {name}");
            }
        }
    }

    #[test]
    fn a_users_list_links_its_pages_by_account_id() {
        // Given the Link forms of a user's followers, by ID as live
        // `users/gaearon/followers?per_page=1` answers (2026-12-06) and by login
        let yes = |_: &str| true;
        let with_link = |link: &str| {
            let mut h = github_headers();
            h.insert("link", http::HeaderValue::from_str(link).unwrap());
            h
        };
        let by_id = with_link(
            r#"<https://api.github.com/user/810438/followers?per_page=1&page=2>; rel="next""#,
        );
        let by_login = with_link(
            r#"<https://api.github.com/users/gaearon/followers?per_page=1&page=2>; rel="next""#,
        );

        // When each is checked as the answer of the list by login and by ID
        let named = check(
            &exchange("GET", "/users/gaearon/followers", 200, &by_id, b"[]"),
            &yes,
        );
        let named_by_login = check(
            &exchange("GET", "/users/gaearon/followers", 200, &by_login, b"[]"),
            &yes,
        );
        let aliased = check(
            &exchange("GET", "/user/810438/followers", 200, &by_id, b"[]"),
            &yes,
        );

        // Then only the ID form passes
        assert!(named.is_ok(), "{named:?}");
        assert!(named_by_login.is_err());
        assert!(aliased.is_ok(), "{aliased:?}");
    }

    #[test]
    fn a_users_list_by_a_written_out_id_or_a_builtin_login_keeps_its_link_form() {
        // Given the canonical ID link of user 1001, and the login links of the built-in `github`
        // organization and `web-flow` user, which `docs/fidelity.md` says keep their pages by
        // login
        let yes = |_: &str| true;
        let with_link = |link: &str| {
            let mut h = github_headers();
            h.insert("link", http::HeaderValue::from_str(link).unwrap());
            h
        };
        let by_id = with_link(r#"<https://api.github.com/user/1001/followers?page=2>; rel="next""#);
        let github =
            with_link(r#"<https://api.github.com/users/github/followers?page=2>; rel="next""#);
        let other =
            with_link(r#"<https://api.github.com/users/alice/followers?page=2>; rel="next""#);

        // When the ID list is asked with a zero-padded and a percent-encoded ID, and the
        // login lists of `github` and of an ordinary user answer by login
        let padded = check(
            &exchange("GET", "/user/01001/followers", 200, &by_id, b"[]"),
            &yes,
        );
        let encoded = check(
            &exchange("GET", "/user/%31%30%30%31/followers", 200, &by_id, b"[]"),
            &yes,
        );
        let builtin = check(
            &exchange("GET", "/users/github/followers", 200, &github, b"[]"),
            &yes,
        );
        let escaped =
            with_link(r#"<https://api.github.com/users/%67ithub/followers?page=2>; rel="next""#);
        let builtin_escaped = check(
            &exchange("GET", "/users/%67ithub/followers", 200, &escaped, b"[]"),
            &yes,
        );
        let web_flow =
            with_link(r#"<https://api.github.com/users/web-flow/gpg_keys?page=2>; rel="next""#);
        let builtin_web_flow = check(
            &exchange("GET", "/users/web-flow/gpg_keys", 200, &web_flow, b"[]"),
            &yes,
        );
        let ordinary = check(
            &exchange("GET", "/users/alice/followers", 200, &other, b"[]"),
            &yes,
        );

        // Then the aliases and the built-in logins pass, also escaped, and an ordinary user still
        // needs the ID form
        assert!(padded.is_ok(), "{padded:?}");
        assert!(encoded.is_ok(), "{encoded:?}");
        assert!(builtin.is_ok(), "{builtin:?}");
        assert!(builtin_escaped.is_ok(), "{builtin_escaped:?}");
        assert!(builtin_web_flow.is_ok(), "{builtin_web_flow:?}");
        assert!(ordinary.is_err());
    }

    #[test]
    fn by_id_aliases_check_as_their_operation_and_links_take_githubs_by_id_form() {
        // Given api.github.com's Link forms, read from live answers on cli/cli and cli
        let yes = |_: &str| true;
        let with_link = |link: &str| {
            let mut h = github_headers();
            h.insert("link", http::HeaderValue::from_str(link).unwrap());
            h
        };
        let by_id = with_link(
            r#"<https://api.github.com/repositories/212613049/labels?per_page=1&page=2>; rel="next""#,
        );
        let by_name =
            with_link(r#"<https://api.github.com/repos/o/r/labels?per_page=1&page=2>; rel="next""#);
        let org_by_id = with_link(
            r#"<https://api.github.com/organizations/59704711/repos?per_page=1&page=2>; rel="next""#,
        );
        let other_tail = with_link(
            r#"<https://api.github.com/repositories/212613049/issues?per_page=1&page=2>; rel="next""#,
        );
        // When
        let listed = check(
            &exchange("GET", "/repos/o/r/labels", 200, &by_id, b"[]"),
            &yes,
        );
        let aliased = check(
            &exchange("GET", "/repositories/212613049/labels", 200, &by_id, b"[]"),
            &yes,
        );
        let encoded = check(
            &exchange(
                "GET",
                "/repositories/%3212613049/labels",
                200,
                &by_id,
                b"[]",
            ),
            &yes,
        );
        let org = check(
            &exchange("GET", "/orgs/o/repos", 200, &org_by_id, b"[]"),
            &yes,
        );
        let encoded_org = check(
            &exchange(
                "GET",
                "/organizations/%359704711/repos",
                200,
                &org_by_id,
                b"[]",
            ),
            &yes,
        );
        let signed = check(
            &exchange(
                "GET",
                "/repositories/%2B212613049/labels",
                200,
                &by_id,
                b"[]",
            ),
            &yes,
        );
        // Then
        let labels = Checked {
            route: "GET /repos/{owner}/{repo}/labels".to_owned(),
            status: 200,
        };
        assert_eq!(listed, Ok(labels.clone()));
        assert_eq!(aliased, Ok(labels.clone()));
        assert_eq!(encoded, Ok(labels));
        assert!(org.is_ok(), "{org:?}");
        assert!(encoded_org.is_ok(), "{encoded_org:?}");
        assert!(signed.is_err());
        assert!(
            check(
                &exchange("GET", "/repos/o/r/labels", 200, &by_name, b"[]"),
                &yes
            )
            .is_err()
        );
        assert!(
            check(
                &exchange("GET", "/repos/o/r/labels", 200, &other_tail, b"[]"),
                &yes
            )
            .is_err()
        );
        assert!(check(&exchange("GET", "/orgs/o/repos", 200, &by_id, b"[]"), &yes).is_err());
    }

    #[test]
    fn a_link_may_be_a_uri_template_of_the_request_path() {
        // Given the Link of live `GET /users?since=49699332&per_page=2` (2026-12-01)
        let mut headers = github_headers();
        headers.insert(
            "link",
            http::HeaderValue::from_static(
                r#"<https://api.github.com/users?since=49699334&per_page=2>; rel="next", <https://api.github.com/users{?since}>; rel="first""#,
            ),
        );

        // When the list answers with it, and when another list does
        let users = check(&exchange("GET", "/users", 200, &headers, b"[]"), &|_| true);
        let other = check(
            &exchange("GET", "/repos/o/r/labels", 200, &headers, b"[]"),
            &|_| true,
        );

        // Then the template counts as its path
        assert!(users.is_ok(), "{users:?}");
        assert!(other.is_err());

        // When the template is not closed, or is no query template
        for broken in [
            "/users{broken",
            "/users{?since",
            "/users{?}",
            "/users{?since,}",
            "/users{since}",
        ] {
            let mut headers = github_headers();
            let link = format!(r#"<https://api.github.com{broken}>; rel="first""#);
            headers.insert("link", http::HeaderValue::from_str(&link).unwrap());
            let answer = check(&exchange("GET", "/users", 200, &headers, b"[]"), &|_| true);

            // Then it is not the request path
            assert!(answer.is_err(), "{broken}");
        }

        // When the template is the next link, which a client could not follow
        let mut headers = github_headers();
        headers.insert(
            "link",
            http::HeaderValue::from_static(r#"<https://api.github.com/users{?since}>; rel="next""#),
        );
        let next = check(&exchange("GET", "/users", 200, &headers, b"[]"), &|_| true);

        // Then it is refused
        assert!(next.is_err());
    }

    #[test]
    fn a_by_id_path_the_server_refuses_takes_no_success_answer() {
        // Given IDs the server refuses: a sign before an org ID and a run of digits past i64
        let h = github_headers();
        let yes = |_: &str| true;
        let not_found = br#"{"message":"Not Found","documentation_url":"https://docs.github.com/rest/orgs/members#check-public-organization-membership-for-a-user","status":"404"}"#;
        let member = |path| check(&exchange("GET", path, 204, &h, b""), &yes);
        // When each answers a success, and the signed org ID answers 404
        let encoded_sign = member("/organizations/%2B9919/public_members/aashah");
        let sign = member("/organizations/+9919/public_members/aashah");
        let too_big = check(
            &exchange(
                "GET",
                "/repositories/9223372036854775808/labels",
                200,
                &h,
                b"[]",
            ),
            &yes,
        );
        let refused = check(
            &exchange(
                "GET",
                "/organizations/%2B9919/public_members/aashah",
                404,
                &h,
                not_found,
            ),
            &yes,
        );
        let too_big_not_found = check(
            &exchange(
                "GET",
                "/repositories/9223372036854775808/labels",
                404,
                &h,
                not_found,
            ),
            &yes,
        );
        // Then only the 404 passes, the digits pass, and the bare repository route keeps its sign
        assert!(encoded_sign.is_err(), "{encoded_sign:?}");
        assert!(sign.is_err(), "{sign:?}");
        assert!(too_big.is_err(), "{too_big:?}");
        assert!(refused.is_ok(), "{refused:?}");
        assert!(too_big_not_found.is_ok(), "{too_big_not_found:?}");
        assert!(member("/organizations/%399919/public_members/aashah").is_ok());
    }

    fn documented_example(template: &str, name: &str) -> Value {
        let doc = &OPENAPI.doc;
        let response = resolve(doc, &doc["paths"][template]["get"]["responses"]["200"]);
        let example = resolve(
            doc,
            &response["content"]["application/json"]["examples"][name],
        );
        example["value"].clone()
    }

    fn documented_repository() -> Vec<u8> {
        let mut repository = documented_example("/repos/{owner}/{repo}", "default-response");
        repository["language"] = Value::Null;
        repository["source"]["language"] = Value::Null;
        serde_json::to_vec(&repository).unwrap()
    }

    #[test]
    fn the_bare_repository_by_id_route_takes_a_success_only_at_an_id_with_an_optional_plus() {
        // Given GitHub's documented repository, with the `language` its example leaves out and
        // its schema requires, and IDs that are not, are, or carry a sign
        let h = github_headers();
        let yes = |_: &str| true;
        let repository = documented_repository();
        let get = |path| check(&exchange("GET", path, 200, &h, &repository), &yes);
        // When each answers 200
        // Then only digits with an optional plus pass, as live GitHub answers 404 to the others
        for path in [
            "/repositories/notanumber",
            "/repositories/-1",
            "/repositories/9223372036854775808",
        ] {
            assert!(get(path).is_err(), "{path}");
        }
        for path in ["/repositories/+1296269", "/repositories/%2B1296269"] {
            let checked = get(path);
            assert_eq!(
                checked,
                Ok(Checked {
                    route: "GET /repositories/{repository_id}".to_owned(),
                    status: 200
                }),
                "{path}"
            );
        }
    }

    #[test]
    fn a_refused_org_id_takes_an_error_github_answers_before_the_lookup() {
        // Given a signed org ID and the errors GitHub answers before it looks up the org
        let yes = |_: &str| true;
        let path = "/organizations/+9919/public_members/aashah";
        let mut unversioned = github_headers();
        unversioned.remove("x-github-api-version-selected");
        let old_version = HeaderMap::from_iter([(
            http::HeaderName::from_static("x-github-api-version"),
            "2019-01-01".parse().unwrap(),
        )]);
        let token =
            HeaderMap::from_iter([(http::header::AUTHORIZATION, "token bad".parse().unwrap())]);
        let xml = HeaderMap::from_iter([(http::header::ACCEPT, "text/xml".parse().unwrap())]);
        let h = github_headers();
        let version =
            br#"{"message":"m","documentation_url":"https://docs.github.com/rest","status":"400"}"#;
        let credentials =
            br#"{"message":"m","documentation_url":"https://docs.github.com/rest","status":"401"}"#;
        let media =
            br#"{"message":"m","documentation_url":"https://docs.github.com/rest","status":"415"}"#;
        let cases: [(&HeaderMap, u16, &HeaderMap, &[u8]); 3] = [
            (&old_version, 400, &unversioned, version),
            (&token, 401, &h, credentials),
            (&xml, 415, &h, media),
        ];
        for (request_headers, status, headers, body) in cases {
            // When the org ID's route answers the error
            let answer = Exchange {
                request_headers,
                ..exchange("GET", path, status, headers, body)
            };
            // Then the checker takes it as the operation's answer
            assert_eq!(
                check(&answer, &yes),
                Ok(Checked {
                    route: "GET /organizations/{org_id}/public_members/{username}".to_owned(),
                    status
                }),
                "{status}"
            );
        }
    }

    #[test]
    fn an_invalid_percent_escape_takes_only_githubs_invalid_request() {
        // Given GitHub's invalid-request 400, as live GitHub answers GET /zen%ZZ
        let h = github_headers();
        let yes = |_: &str| true;
        let invalid = br#"{"message":"You have sent an invalid request. Please do not send this request again.","documentation_url":"https://developer.github.com/v3/","status":"400"}"#;
        let labels = |path, query, status, body| {
            check(
                &Exchange {
                    query,
                    ..exchange("GET", path, status, &h, body)
                },
                &yes,
            )
        };
        // When a path or query with an invalid escape answers 400, 404 or 200
        // Then only the 400 passes, and a valid escape still takes a success
        assert!(labels("/zen%ZZ", "", 400, invalid).is_ok());
        assert!(
            labels(
                "/organizations/9919%/public_members/aashah",
                "",
                400,
                invalid
            )
            .is_ok()
        );
        assert!(labels("/zen%ZZ", "", 404, invalid).is_err());
        assert!(labels("/repos/o/r/labels%G", "", 200, b"[]").is_err());
        assert!(labels("/repos/o/r/labels", "q=%GG", 200, b"[]").is_err());
        assert!(labels("/repos/o/r/labels", "q=%", 200, b"[]").is_err());
        assert!(labels("/repos/o/r/labels", "q=%41", 200, b"[]").is_ok());
    }

    #[test]
    fn an_invalid_escape_outside_the_bundle_takes_only_the_invalid_request() {
        // Given the server's invalid-request 400 and the paths it does not check for escapes
        let h = github_headers();
        let yes = |_: &str| true;
        let invalid = br#"{"message":"You have sent an invalid request. Please do not send this request again.","documentation_url":"https://developer.github.com/v3/","status":"400"}"#;
        let answer = |method, path, query, status, body| {
            check(
                &Exchange {
                    query,
                    ..exchange(method, path, status, &h, body)
                },
                &yes,
            )
        };
        // When a path outside the bundle has an invalid escape in its query
        // Then only the invalid-request 400 passes, where the server checks escapes
        let token = "/_actions/token";
        assert!(answer("GET", token, "audience=%GG", 200, br#"{"value":"v"}"#).is_err());
        assert!(answer("GET", token, "audience=%GG", 400, invalid).is_ok());
        let authorize = "/login/oauth/authorize";
        assert!(answer("GET", authorize, "state=%GG", 302, b"").is_err());
        assert!(answer("GET", authorize, "state=%GG", 400, invalid).is_ok());
        assert!(answer("GET", "/orgs/o/sso", "x=%GG", 302, b"").is_err());
        assert!(answer("PUT", "/graphql", "x=%GG", 404, b"{}").is_err());
        assert!(answer("POST", "/graphql", "x=%GG", 200, b"{}").is_ok());
        assert!(answer("GET", "/_hubdouble/log", "after=%GG", 200, b"{}").is_ok());
    }

    #[test]
    fn a_head_request_takes_the_get_route_with_an_empty_body() {
        // Given the answers the server sends to HEAD, from the GET route without its body
        let h = github_headers();
        let yes = |_: &str| true;
        let route = |path| check(&exchange("HEAD", path, 200, &h, b""), &yes).map(|c| c.route);
        // When HEAD asks a route as written, an aliased route and a by-ID path
        // Then each resolves to its GET route
        assert_eq!(
            route("/repos/o/r/labels"),
            Ok("GET /repos/{owner}/{repo}/labels".to_owned())
        );
        assert_eq!(
            route("/repositories/1"),
            Ok("GET /repositories/{repository_id}".to_owned())
        );
        assert_eq!(
            route("/repositories/1/labels"),
            Ok("GET /repos/{owner}/{repo}/labels".to_owned())
        );
        // When a HEAD answer has a body
        let with_body = exchange("HEAD", "/repositories/1/labels", 200, &h, b"[]");
        // Then the checker refuses it
        assert!(check(&with_body, &yes).is_err());
        // When a HEAD answer has a media type that its GET route does not document
        let mut html = github_headers();
        html.insert("content-type", "text/html".parse().unwrap());
        let wrong_type = exchange("HEAD", "/repos/o/r/labels", 200, &html, b"");
        // Then the checker refuses it
        assert!(check(&wrong_type, &yes).is_err());
    }

    fn answer_with(
        path: &str,
        status: u16,
        accept: &str,
        content_type: &str,
        body: &[u8],
    ) -> Result<(), Vec<String>> {
        let mut h = github_headers();
        h.insert("content-type", content_type.parse().unwrap());
        let mut request = HeaderMap::new();
        request.insert("accept", accept.parse().unwrap());
        check(
            &Exchange {
                request_headers: &request,
                ..exchange("GET", path, status, &h, body)
            },
            &|_| true,
        )
        .map(|_| ())
    }

    #[test]
    fn a_documented_error_matches_the_schema_of_the_media_type_it_answers_in() {
        // Given an error body that GitHub's basic error takes and its SCIM error refuses, as
        // its schemas are no array
        let body = br#"{"message":"m","documentation_url":"https://docs.github.com","status":"400","schemas":"none"}"#;
        // When the delivery list's documented 400 answers it as JSON and as SCIM JSON
        let path = "/app/hook/deliveries";
        // Then the checker takes the JSON answer and refuses the SCIM one
        assert_eq!(
            answer_with(path, 400, "application/json", "application/json", body),
            Ok(())
        );
        assert!(answer_with(path, 400, "application/json", "application/scim+json", body).is_err());
    }

    #[test]
    fn a_documented_redirect_needs_a_location_and_a_json_body_where_the_docs_give_one() {
        // Given the repository read's documented 301, which has a JSON body, and the content
        // read's documented 302, which has none
        let location = "https://api.github.com/repositories/1";
        let moved = br#"{"message":"Moved Permanently","url":"https://api.github.com/repositories/1","documentation_url":"https://docs.github.com"}"#;
        let answer = |method, path, status, with_location: bool, body: &[u8]| {
            let mut h = github_headers();
            if with_location {
                h.insert("location", location.parse().unwrap());
            }
            check(&exchange(method, path, status, &h, body), &|_| true).map(|_| ())
        };
        let repo = "/repos/o/r";
        let content = "/repos/o/r/contents/README.md";
        // When either answers without Location, on GET or HEAD
        // Then the checker refuses it
        assert!(answer("GET", repo, 301, false, moved).is_err());
        assert!(answer("HEAD", repo, 301, false, b"").is_err());
        assert!(answer("GET", content, 302, false, b"").is_err());
        // When the 301's body names another URL than its Location
        let elsewhere = br#"{"message":"Moved Permanently","url":"https://api.github.com/repositories/2","documentation_url":"https://docs.github.com"}"#;
        // Then the checker refuses it, and takes the answers with Location
        assert!(answer("GET", repo, 301, true, elsewhere).is_err());
        assert_eq!(answer("GET", repo, 301, true, moved), Ok(()));
        assert_eq!(answer("HEAD", repo, 301, true, b""), Ok(()));
        assert_eq!(answer("GET", content, 302, true, b""), Ok(()));
    }

    #[test]
    fn a_json_answer_needs_an_accept_that_github_answers_with_json() {
        // Given the docs' repository, and their JSON file and directory contents
        let json = "application/json";
        let repo = documented_repository();
        let contents = "/repos/{owner}/{repo}/contents/{path}";
        let file = documented_example(contents, "response-if-content-is-a-file");
        let directory = documented_example(contents, "response-if-content-is-a-directory");
        let file = serde_json::to_vec(&file).unwrap();
        let directory = serde_json::to_vec(&directory).unwrap();
        let content = "/repos/o/r/contents/README.md";
        let raw_json = "application/vnd.github.raw+json";
        // When the repository answers an Accept of a range that plan section 4.7 serves
        // Then the checker takes it
        for accept in [
            "TEXT/*",
            "application/*",
            "text/html, */*",
            "application/vnd.github+json",
        ] {
            assert_eq!(
                answer_with("/repos/o/r", 200, accept, json, &repo),
                Ok(()),
                "{accept}"
            );
        }
        // When the file and the directory answer an Accept of the raw+json variant as JSON
        // Then the checker refuses the file, which GitHub sends raw, and takes the directory
        assert!(answer_with(content, 200, raw_json, json, &file).is_err());
        assert_eq!(
            answer_with(content, 200, raw_json, json, &directory),
            Ok(())
        );
        assert_eq!(answer_with(content, 200, json, json, &file), Ok(()));
        // When the file answers as JSON an Accept whose raw range ranks over a wildcard or
        // after application/*, which live GitHub answered raw on 2026-12-01
        // Then the checker refuses it, and takes the JSON when */* ranks first, as GitHub does
        for accept in [
            "*/*, application/vnd.github.raw",
            "application/vnd.github.raw, */*;q=0.4",
            "application/*, application/vnd.github.raw",
            "application/*, application/vnd.github.raw;q=0.5",
        ] {
            assert!(
                answer_with(content, 200, accept, json, &file).is_err(),
                "{accept}"
            );
        }
        let any_first = "*/*, application/vnd.github.raw;q=0.5";
        assert_eq!(answer_with(content, 200, any_first, json, &file), Ok(()));
        // When the file answers raw where */* ranks first, which live GitHub answered as JSON
        // Then the checker refuses it, and takes the raw answer when the raw range ranks first
        let raw = "application/vnd.github.raw; charset=utf-8";
        assert!(answer_with(content, 200, any_first, raw, b"hello").is_err());
        let raw_first = "application/vnd.github.raw, */*;q=0.4";
        assert_eq!(answer_with(content, 200, raw_first, raw, b"hello"), Ok(()));
        // When a blob answers its text where */* ranks over the raw range, which live GitHub
        // answered as JSON on 2026-12-01, and where the raw range ranks first, which GitHub
        // answered as text/plain
        // Then the checker refuses the first and takes the second
        let blob = "/repos/o/r/git/blobs/980a0d5f19a64b4b30a87d4206aade58726b60e3";
        let text = "text/plain; charset=utf-8";
        assert!(answer_with(blob, 200, any_first, text, b"Hello World!\n").is_err());
        let raw_before = "application/vnd.github.raw;q=0.5, */*;q=0.4";
        assert_eq!(
            answer_with(blob, 200, raw_before, text, b"Hello World!\n"),
            Ok(())
        );
        // When the directory answers its list to an object range that */* ranks over, which
        // live GitHub answered with the list on 2026-12-01, and to an object range that ranks
        // first, which GitHub answered with an object
        // Then the checker takes the first and refuses the second
        let object_after = "*/*, application/vnd.github.object;q=0.5";
        assert_eq!(
            answer_with(content, 200, object_after, json, &directory),
            Ok(())
        );
        let object_first = "application/vnd.github.object;q=0.5, */*;q=0.4";
        assert!(answer_with(content, 200, object_first, json, &directory).is_err());
    }

    #[test]
    fn an_answer_takes_only_a_documented_media_type_that_accept_allows() {
        // Given a JSON repository read, a commit read that also documents a diff and a SHA, a
        // pull request read and a content read that GitHub also serves as text
        let yes = |_: &str| true;
        let answer = |path, accept: &str, content_type: &str| {
            answer_with(path, 200, accept, content_type, b"diff --git")
        };
        let repo = "/repos/o/r";
        let commit = "/repos/o/r/commits/main";
        let pull = "/repos/o/r/pulls/1";
        let content = "/repos/o/r/contents/README.md";
        let raw = "application/vnd.github.raw";
        // When an answer has a media type that Accept names but the operation does not document,
        // or a documented one that Accept does not name
        // Then the checker refuses it
        assert!(answer(repo, "application/json, text/html", "text/html").is_err());
        assert!(answer(commit, "application/json, text/html", "text/html").is_err());
        assert!(answer(commit, "application/json", "application/vnd.github.diff").is_err());
        assert!(answer(repo, &format!("text/html, {raw}"), raw).is_err());
        // When a JSON answer that the docs' example gives, with the label and team fields its
        // example leaves out, comes to an Accept that names only a type the operation serves
        // instead, or only a type the operation does not serve
        let json = "application/json";
        let diff = "application/vnd.github.diff";
        let mut pull_request =
            documented_example("/repos/{owner}/{repo}/pulls/{pull_number}", "default");
        pull_request["labels"] = Value::Array(Vec::new());
        pull_request["requested_teams"] = Value::Array(Vec::new());
        let pull_body = serde_json::to_vec(&pull_request).unwrap();
        let repo_body = documented_repository();
        assert_eq!(answer_with(pull, 200, json, json, &pull_body), Ok(()));
        // Then the checker refuses both, as GitHub answers 415 to the second
        assert!(answer_with(pull, 200, diff, json, &pull_body).is_err());
        assert!(answer_with(repo, 200, "text/html", json, &repo_body).is_err());
        // When an error answers in a media type that Accept names, with a valid error body
        let forbidden =
            br#"{"message":"m","documentation_url":"https://docs.github.com","status":"403"}"#;
        // Then the checker refuses it, as the docs give errors as JSON
        assert!(answer_with(content, 403, raw, raw, forbidden).is_err());
        assert_eq!(
            answer_with(content, 403, raw, "application/json", forbidden),
            Ok(())
        );
        // When a prose error or redirect, on GET or HEAD, has a JSON body but another media type
        let unsupported =
            br#"{"message":"m","documentation_url":"https://docs.github.com","status":"415"}"#;
        let moved = br#"{"message":"Moved Permanently","url":"https://api.github.com/repositories/1","documentation_url":"https://docs.github.com"}"#;
        let head_with = |status, content_type: &str| {
            let mut h = github_headers();
            h.insert("content-type", content_type.parse().unwrap());
            h.insert(
                "location",
                "https://api.github.com/repositories/1".parse().unwrap(),
            );
            check(&exchange("HEAD", pull, status, &h, b""), &yes).map(|_| ())
        };
        let redirect_with = |content_type: &str| {
            let mut h = github_headers();
            h.insert("content-type", content_type.parse().unwrap());
            h.insert(
                "location",
                "https://api.github.com/repositories/1".parse().unwrap(),
            );
            check(&exchange("GET", pull, 301, &h, moved), &yes).map(|_| ())
        };
        // Then the checker refuses it, and takes it as JSON
        let html = "text/html";
        assert!(answer_with(pull, 415, html, "text/plain", unsupported).is_err());
        assert!(answer_with(pull, 403, diff, diff, forbidden).is_err());
        assert_eq!(answer_with(pull, 415, html, json, unsupported), Ok(()));
        assert!(head_with(403, diff).is_err());
        assert_eq!(head_with(403, json), Ok(()));
        assert!(redirect_with("text/plain").is_err());
        assert!(head_with(301, "text/plain").is_err());
        assert_eq!(redirect_with(json), Ok(()));
        assert_eq!(head_with(301, json), Ok(()));
        // When the documented diff, a v3 alias of the documented SHA, or an undocumented variant
        // that GitHub serves answers an Accept that asks for it
        // Then the checker takes it
        assert_eq!(
            answer(
                commit,
                "application/json, application/vnd.github.diff",
                "application/vnd.github.diff"
            ),
            Ok(())
        );
        let v3_sha = "application/vnd.github.v3.sha";
        assert_eq!(answer(commit, v3_sha, v3_sha), Ok(()));
        assert_eq!(answer(pull, diff, diff), Ok(()));
        assert_eq!(answer(content, raw, raw), Ok(()));
    }

    #[test]
    fn a_raw_answer_follows_quoted_ranges_listed_types_and_the_vendor_rules_of_its_read() {
        // Given a file and a blob read, and Accept headers that live GitHub answered raw on
        // 2026-12-01: a quoted comma inside a range, a raw+json range after a JSON one or
        // alone, a vendor range under another type, vnd. in upper case, which only the file
        // read serves, and a diff range before a raw one, which neither read serves as a diff
        let content = "/repos/o/r/contents/README.md";
        let blob = "/repos/o/r/git/blobs/980a0d5f19a64b4b30a87d4206aade58726b60e3";
        let raw = b"Hello World!\n";
        let diff_raw = "application/vnd.github.diff, application/vnd.github.raw";
        let raw_json = "application/vnd.github.raw+json";
        for (path, accept, content_type) in [
            (
                content,
                diff_raw,
                "application/vnd.github.diff,application/vnd.github.raw; charset=utf-8",
            ),
            (blob, diff_raw, "text/plain; charset=utf-8"),
            (blob, raw_json, "text/plain; charset=utf-8"),
            (
                content,
                r#"application/vnd.github.raw;x="a,b", application/json"#,
                "application/vnd.github.raw,application/json; charset=utf-8",
            ),
            (
                content,
                "application/json, application/vnd.github.raw+json",
                "application/json,application/vnd.github.raw+json; charset=utf-8",
            ),
            (
                content,
                "audio/vnd.github.raw",
                "audio/vnd.github.raw; charset=utf-8",
            ),
            (
                content,
                "application/VND.GitHub.v3.raw",
                "application/VND.GitHub.v3.raw; charset=utf-8",
            ),
            (blob, "audio/vnd.github.raw", "text/plain; charset=utf-8"),
            (
                blob,
                "application/json, application/vnd.github.raw+json",
                "text/plain; charset=utf-8",
            ),
            (
                content,
                "application/vnd.github.raw+foo",
                "application/vnd.github.raw+foo; charset=utf-8",
            ),
            (
                blob,
                "application/vnd.github.raw+foo",
                "text/plain; charset=utf-8",
            ),
            (
                content,
                "application/vnd.github.foo.raw",
                "application/vnd.github.foo.raw; charset=utf-8",
            ),
            (
                blob,
                "application/vnd.github.foo.raw",
                "text/plain; charset=utf-8",
            ),
            (
                blob,
                "application/vnd.github.raw.foo",
                "text/plain; charset=utf-8",
            ),
        ] {
            // When the read answers the raw text with that type
            // Then the checker takes it
            assert_eq!(
                answer_with(path, 200, accept, content_type, raw),
                Ok(()),
                "{accept}"
            );
        }
        // When the blob read answers raw to vnd. in upper case, which GitHub refused with 415,
        // or its JSON to a raw+json range, which GitHub answered raw
        let json = "application/json";
        let blob_json = serde_json::to_vec(&documented_example(
            "/repos/{owner}/{repo}/git/blobs/{file_sha}",
            "default",
        ))
        .unwrap();
        // Then the checker refuses both, and takes the JSON for a JSON Accept
        assert!(answer_with(blob, 200, "application/VND.github.raw", "text/plain", raw).is_err());
        assert!(answer_with(blob, 200, raw_json, json, &blob_json).is_err());
        assert_eq!(answer_with(blob, 200, json, json, &blob_json), Ok(()));
        // And it refuses the JSON blob for each Accept that GitHub answered raw
        for accept in [
            "application/json, application/vnd.github.raw+json",
            "application/vnd.github.foo.raw",
        ] {
            assert!(
                answer_with(blob, 200, accept, json, &blob_json).is_err(),
                "{accept}"
            );
        }
    }

    #[test]
    fn a_commit_answer_follows_a_diff_or_patch_named_anywhere_in_a_github_range() {
        // Given a commit read, and Accept headers that live GitHub answered with a diff, a
        // patch or a sha on 2026-12-01: the form as the last dotted name, before a format,
        // after a JSON range and before a */* of lower quality
        let commit = "/repos/o/r/commits/7fd1a60b01f91b314f59955a4e4d4e80d8edf11d";
        let diff: &[u8] = b"diff --git a/README b/README\n";
        let sha: &[u8] = b"7fd1a60b01f91b314f59955a4e4d4e80d8edf11d";
        let json = "application/json";
        let mut documented = documented_example("/repos/{owner}/{repo}/commits/{ref}", "default");
        documented["files"] = Value::Array(Vec::new());
        let commit_json = serde_json::to_vec(&documented).unwrap();
        assert_eq!(answer_with(commit, 200, json, json, &commit_json), Ok(()));
        for (accept, content_type, text) in [
            (
                "application/vnd.github.foo.diff",
                "application/vnd.github.foo.diff; charset=utf-8",
                diff,
            ),
            (
                "application/vnd.github.diff+foo",
                "application/vnd.github.diff+foo; charset=utf-8",
                diff,
            ),
            (
                "application/vnd.github.diff+json",
                "application/vnd.github.diff+json; charset=utf-8",
                diff,
            ),
            (
                "application/vnd.github.sha+json",
                "application/vnd.github.sha+json; charset=utf-8",
                sha,
            ),
            (
                "application/json, application/vnd.github.diff",
                "application/json,application/vnd.github.diff; charset=utf-8",
                diff,
            ),
            (
                "application/vnd.github.v3+json, application/vnd.github.foo.patch",
                "application/vnd.github.v3+json,application/vnd.github.foo.patch; charset=utf-8",
                diff,
            ),
            (
                "application/vnd.github.diff, */*;q=0.1",
                "application/vnd.github.diff,*/*; charset=utf-8",
                diff,
            ),
        ] {
            // When the read answers the text with that type
            // Then the checker takes it, and refuses a JSON answer
            assert_eq!(
                answer_with(commit, 200, accept, content_type, text),
                Ok(()),
                "{accept}"
            );
            assert!(
                answer_with(commit, 200, accept, json, &commit_json).is_err(),
                "{accept}"
            );
        }
    }

    #[test]
    fn an_accept_that_github_answers_with_415_takes_only_the_answers_checked_before_it() {
        // Given a JSON Accept and an Accept that GitHub answers with 415
        let json = "application/json";
        let html = "text/html";
        let exchange_with = |path, status, accept: &str, auth: Option<&str>, body: &[u8]| {
            let mut h = github_headers();
            h.insert("content-type", json.parse().unwrap());
            h.insert(
                "location",
                "https://api.github.com/repositories/1".parse().unwrap(),
            );
            let mut request = HeaderMap::new();
            request.insert("accept", accept.parse().unwrap());
            if let Some(auth) = auth {
                request.insert("authorization", auth.parse().unwrap());
            }
            check(
                &Exchange {
                    request_headers: &request,
                    ..exchange("GET", path, status, &h, body)
                },
                &|_| true,
            )
            .map(|_| ())
        };
        let absent =
            br#"{"message":"Not Found","documentation_url":"https://docs.github.com/rest","status":"404"}"#;
        let moved = br#"{"message":"Moved Permanently","url":"https://api.github.com/repositories/1","documentation_url":"https://docs.github.com"}"#;
        let credentials = br#"{"message":"Bad credentials","documentation_url":"https://docs.github.com/rest","status":"401"}"#;
        for accept in [json, html] {
            // When an absent repository answers 404, a moved one 301, and bad credentials 401
            let not_found = exchange_with("/repos/o/absent", 404, accept, None, absent);
            let redirect = exchange_with("/repos/o/r/pulls/1", 301, accept, None, moved);
            let bad = exchange_with("/repos/o/r", 401, accept, Some("token bad"), credentials);
            // Then the JSON Accept takes all three, and the other takes only the 401, as the
            // credentials check comes before the 415 and the repository lookup after it
            assert_eq!(not_found.is_ok(), accept == json, "{accept} 404");
            assert_eq!(redirect.is_ok(), accept == json, "{accept} 301");
            assert_eq!(bad, Ok(()), "{accept} 401");
        }
        // When an anonymous read answers 401 to the Accept GitHub refuses, on a public
        // repository, its issues, a user by ID, the authenticated user, an App route, an
        // installation route, the repository's hooks and an organization's teams
        let required = br#"{"message":"Requires authentication","documentation_url":"https://docs.github.com/rest","status":"401"}"#;
        let anonymous = |path| exchange_with(path, 401, html, None, required);
        // Then only the routes that need a sign-in before the 415 take it
        assert!(anonymous("/repos/o/r").is_err());
        assert!(anonymous("/repos/o/r/issues").is_err());
        assert!(anonymous("/user/1").is_err());
        assert_eq!(anonymous("/user"), Ok(()));
        assert_eq!(anonymous("/orgs/o/installation"), Ok(()));
        assert_eq!(anonymous("/installation/repositories"), Ok(()));
        assert_eq!(anonymous("/repos/o/r/hooks"), Ok(()));
        assert_eq!(anonymous("/orgs/o/teams"), Ok(()));
        // When one of those routes answers an anonymous caller 415 instead
        let unsupported = br#"{"message":"m","documentation_url":"https://docs.github.com/v3/media","status":"415"}"#;
        // Then the checker refuses it, and a signed-in caller takes the 415
        assert!(exchange_with("/user", 415, html, None, unsupported).is_err());
        assert!(exchange_with("/repos/o/r/hooks", 415, html, None, unsupported).is_err());
        assert_eq!(
            exchange_with("/user", 415, html, Some("token t"), unsupported),
            Ok(())
        );
        // When a repository read answers 415 to Accept headers that GitHub serves
        let unsupported = br#"{"message":"m","documentation_url":"https://docs.github.com/v3/media","status":"415"}"#;
        // Then the checker refuses each, and takes the 415 to the Accept GitHub refuses
        for accept in [json, "text/*", "application/*", "text/html, */*"] {
            assert!(
                exchange_with("/repos/o/r", 415, accept, None, unsupported).is_err(),
                "{accept}"
            );
        }
        assert_eq!(
            exchange_with("/repos/o/r", 415, html, None, unsupported),
            Ok(())
        );
    }

    #[test]
    fn the_server_routes_outside_the_api_match_the_path_as_sent() {
        // Given the server, which takes health, admin and blob routes before the /api/v3 prefix
        let h = github_headers();
        let yes = |_: &str| true;
        let answer = |path, query| {
            check(
                &Exchange {
                    query,
                    ..exchange("GET", path, 200, &h, b"{}")
                },
                &yes,
            )
            .map(|c| c.route)
        };
        // When the admin root takes an invalid escape, and those routes come under /api/v3
        // Then the admin root is outside the bundle, and the prefixed paths are REST paths
        assert_eq!(
            answer("/_hubdouble", "x=%GG"),
            Ok("GET /_hubdouble".to_owned())
        );
        assert!(answer("/healthz", "").is_ok());
        for path in [
            "/api/v3/healthz",
            "/api/v3/readyz",
            "/api/v3/_hubdouble/log",
            "/api/v3/_blobs/1",
        ] {
            assert!(answer(path, "").is_err(), "{path}");
        }
    }

    #[test]
    fn an_invalid_escape_400_is_json_with_rate_limit_left() {
        // Given GitHub's invalid-request body
        let yes = |_: &str| true;
        let invalid = br#"{"message":"m","documentation_url":"https://developer.github.com/v3/","status":"400"}"#;
        let mut text = github_headers();
        text.insert("content-type", "text/plain".parse().unwrap());
        let mut spent = github_headers();
        spent.insert("x-ratelimit-remaining", "0".parse().unwrap());
        let answer = |headers| check(&exchange("GET", "/zen%ZZ", 400, headers, invalid), &yes);
        // When it answers as text or with no rate limit left
        // Then it fails, and the JSON answer with rate limit left passes
        assert!(answer(&text).is_err());
        assert!(answer(&spent).is_err());
        assert!(answer(&github_headers()).is_ok());
    }

    #[test]
    fn an_org_by_id_sso_path_checks_as_the_sso_route() {
        // Given the server, which answers /organizations/{org_id}/sso from the org's SSO route
        let bare = github_headers();
        let mut redirect = github_headers();
        redirect.insert("location", "http://hubdouble/".parse().unwrap());
        let yes = |_: &str| true;
        let route = |method, path, headers| {
            check(&exchange(method, path, 302, headers, b""), &yes).map(|c| c.route)
        };
        // When GET and HEAD redirect from an org ID
        // Then each is the SSO route
        assert_eq!(
            route("GET", "/organizations/1/sso", &redirect),
            Ok("GET /orgs/{org}/sso".to_owned())
        );
        assert_eq!(
            route("HEAD", "/organizations/1/sso", &redirect),
            Ok("HEAD /orgs/{org}/sso".to_owned())
        );
        // When the redirect has no Location, or the ID is one the server refuses
        // Then it fails
        assert!(route("GET", "/organizations/1/sso", &bare).is_err());
        assert!(route("GET", "/organizations/x/sso", &redirect).is_err());
    }

    #[test]
    fn a_head_answer_is_checked_by_its_status_and_headers_alone() {
        // Given the server's HEAD answers, which keep the GET answer's headers and drop its body
        let h = github_headers();
        let no = |_: &str| false;
        let head = |path, status, body| check(&exchange("HEAD", path, status, &h, body), &no);
        // When an error, an Actions read or a release asset CDN refusal answers HEAD
        // Then each passes without a body to parse
        let html = HeaderMap::from_iter([(http::header::ACCEPT, "text/html".parse().unwrap())]);
        let unsupported = Exchange {
            request_headers: &html,
            ..exchange("HEAD", "/repos/o/r/labels", 415, &h, b"")
        };
        assert!(head("/repos/o/r/labels", 401, b"").is_ok());
        assert!(check(&unsupported, &no).is_ok());
        assert!(head("/zen", 501, b"").is_ok());
        assert!(head("/_actions/token", 200, b"").is_ok());
        assert!(head("/_blobs/1", 618, b"").is_ok());
        // When a HEAD answer outside the bundle has a body
        // Then it fails
        for path in [
            "/graphql",
            "/_blobs/1",
            "/_actions/token",
            "/login/oauth/authorize",
            "/orgs/o/sso",
        ] {
            assert!(head(path, 404, b"x").is_err(), "{path}");
        }
    }

    #[test]
    fn an_invalid_escape_refuses_the_unsupported_version_400() {
        // Given an unsupported version, which GitHub checks after the escape
        let yes = |_: &str| true;
        let old_version = HeaderMap::from_iter([(
            http::HeaderName::from_static("x-github-api-version"),
            "2019-01-01".parse().unwrap(),
        )]);
        let mut unversioned = github_headers();
        unversioned.remove("x-github-api-version-selected");
        let version =
            br#"{"message":"m","documentation_url":"https://docs.github.com/rest","status":"400"}"#;
        let invalid = br#"{"message":"m","documentation_url":"https://developer.github.com/v3/","status":"400"}"#;
        let answer = |body| {
            check(
                &Exchange {
                    request_headers: &old_version,
                    ..exchange("GET", "/zen%ZZ", 400, &unversioned, body)
                },
                &yes,
            )
        };
        // When the path with an invalid escape answers the version error or the invalid request
        // Then only the invalid request passes
        assert!(answer(version).is_err());
        assert!(answer(invalid).is_ok());
    }
}
