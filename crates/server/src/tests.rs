use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{self, HeaderMap, HeaderName};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hubdouble_admin::Registrar;
use hubdouble_model::{ApiError, Config, ManualClock, Requirement, Timestamp};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Blob, Blobs};
use hyper::client::conn::http1::{SendRequest, handshake};
use hyper::ext::ReasonPhrase;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::{Registries, Server};

fn root(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    Reply::json(&json!({ "current_user_url": format!("{}/user", ctx.urls().api) }))
}

#[expect(clippy::unnecessary_wraps, reason = "a handler returns a Result")]
fn zen(_: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    Ok(Reply::raw(
        "text/plain;charset=utf-8",
        "Keep it logically awesome.",
    ))
}

fn boom(_: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    panic!("the handler fails")
}

#[expect(clippy::unnecessary_wraps, reason = "a handler returns a Result")]
fn bearer(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    Ok(Reply::raw(
        "text/plain",
        ctx.header("authorization").unwrap_or_default().to_owned(),
    ))
}

fn own_reset(_: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    Reply::raw("text/plain", "reset").header(HeaderName::from_static("x-ratelimit-reset"), "42")
}

fn register(r: &mut Registrar<'_>) {
    r.rest.extra(
        Method::GET,
        "/_test/own-reset",
        "test/own-reset",
        Requirement::public(),
        own_reset,
    );
    r.rest.extra_authenticating(
        Method::GET,
        "/_test/own-bearer",
        "test/own-bearer",
        Requirement::public(),
        bearer,
    );
    r.rest.extra(
        Method::GET,
        "/_test/github-bearer",
        "test/github-bearer",
        Requirement::public(),
        bearer,
    );
    r.rest.handle("meta/root", Requirement::public(), root);
    r.rest.handle("meta/get-zen", Requirement::public(), zen);
    r.rest
        .handle("meta/get-octocat", Requirement::public(), boom);
}

struct Running {
    addr: SocketAddr,
    server: Server,
    clock: Arc<ManualClock>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

async fn start() -> Running {
    let config = Config {
        addr: "127.0.0.1:0".parse().unwrap(),
        base_url: "http://hubdouble.test".to_owned(),
        max_body_bytes: 64,
        ..Config::default()
    };
    let clock = Arc::new(ManualClock::new(Timestamp::SEED));
    let server =
        Server::start(config, clock.clone(), &|_| None, Registries::new(register)).unwrap();
    let listener = server.bind().await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let serving = server.clone();
    let task = tokio::spawn(async move {
        serving
            .serve(listener, async {
                let _ = stopped.await;
            })
            .await;
    });
    Running {
        addr,
        server,
        clock,
        stop,
        task,
    }
}

async fn connect(addr: SocketAddr) -> SendRequest<Full<Bytes>> {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (sender, conn) = handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(conn);
    sender
}

struct Answer {
    status: StatusCode,
    reason: Option<ReasonPhrase>,
    headers: HeaderMap,
    body: Bytes,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v.to_str().unwrap())
    }
}

async fn send(
    sender: &mut SendRequest<Full<Bytes>>,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: &'static [u8],
) -> Answer {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "hubdouble.test");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = sender
        .send_request(request.body(Full::new(Bytes::from_static(body))).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    Answer {
        status: parts.status,
        reason: parts.extensions.get::<ReasonPhrase>().cloned(),
        headers: parts.headers,
        body: body.collect().await.unwrap().to_bytes(),
    }
}

async fn get(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Answer {
    send(&mut connect(addr).await, Method::GET, path, headers, b"").await
}

#[tokio::test]
async fn health_and_readiness_answer_ok() {
    let s = start().await;
    for path in ["/healthz", "/readyz"] {
        assert_eq!(
            get(s.addr, path, &[]).await.status,
            StatusCode::OK,
            "{path}"
        );
    }
}

#[tokio::test]
async fn only_a_self_authenticating_route_takes_a_bearer_github_does_not_know() {
    let s = start().await;
    let runtime = [("authorization", "Bearer actions-runtime-token")];
    let own = get(s.addr, "/_test/own-bearer", &runtime).await;
    assert_eq!(own.status, StatusCode::OK);
    assert_eq!(own.body, "Bearer actions-runtime-token");
    let github = get(s.addr, "/_test/github-bearer", &runtime).await;
    assert_eq!(github.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_unregistered_operation_answers_501_naming_it() {
    // Given a server where no track registers pulls/list
    let s = start().await;
    // When a client lists pull requests
    let a = get(s.addr, "/repos/o/r/pulls?state=open", &[]).await;
    // Then the answer is GitHub's error shape with 501, and it names the operation
    assert_eq!(a.status, StatusCode::NOT_IMPLEMENTED);
    let body = a.json();
    assert_eq!(body["status"], "501");
    assert!(body["documentation_url"].is_string());
    assert!(body["message"].as_str().unwrap().contains("pulls/list"));
}

#[tokio::test]
async fn a_path_no_operation_matches_answers_404_in_github_shape() {
    let s = start().await;
    let a = get(s.addr, "/no/such/route/here", &[]).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    assert_eq!(a.json()["status"], "404");
    assert!(a.header("content-type").starts_with("application/json"));
}

#[tokio::test]
async fn a_by_id_path_takes_only_digits_as_the_id() {
    // Given a server where no track registers issues/list-for-repo or repos/list-for-org
    let s = start().await;
    // When the by-ID paths are called with digits, percent-encoded digits and a signed ID
    let digits = [
        get(s.addr, "/repositories/1/issues", &[]).await,
        get(s.addr, "/repositories/%31/issues", &[]).await,
        get(s.addr, "/organizations/%31/repos", &[]).await,
    ];
    let signed = [
        get(s.addr, "/repositories/+1/issues", &[]).await,
        get(s.addr, "/repositories/-1/issues", &[]).await,
        get(s.addr, "/organizations/+1/repos", &[]).await,
        get(s.addr, "/organizations/%2B1/repos", &[]).await,
    ];
    // Then only the digits reach the aliased operation, and a signed ID matches no route
    for answer in &digits {
        assert_eq!(answer.status, StatusCode::NOT_IMPLEMENTED);
    }
    for answer in &signed {
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn an_invalid_percent_escape_answers_400_before_routing() {
    // Given a server where meta/get-zen is served and repository and user reads are not
    let s = start().await;
    // When paths and a query carry a `%` without two hex digits after it
    let invalid = [
        get(s.addr, "/repositories/1296269%GG/issues", &[]).await,
        get(s.addr, "/organizations/9919%/public_members/aashah", &[]).await,
        get(s.addr, "/repos/octocat/Hello-World%GG", &[]).await,
        get(s.addr, "/users/octocat%G", &[]).await,
        get(s.addr, "/zen%ZZ", &[]).await,
        get(s.addr, "/repos/octocat/Hello-World/issues?q=%GG", &[]).await,
    ];
    let not_utf8 = get(s.addr, "/repositories/1296269%FF/issues", &[]).await;
    // Then each answers GitHub's invalid request error, and a valid escape still routes
    for answer in &invalid {
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            answer.header("content-type"),
            "application/json; charset=utf-8"
        );
        let body = answer.json();
        assert_eq!(
            body["message"],
            "You have sent an invalid request. Please do not send this request again."
        );
        assert_eq!(
            body["documentation_url"],
            "https://developer.github.com/v3/"
        );
    }
    assert_eq!(not_utf8.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_invalid_percent_escape_answers_400_before_the_version_and_the_body() {
    // Given a server that takes at most 64 body bytes
    let s = start().await;
    let oversized: &'static [u8] = &[b'x'; 65];
    let unsupported = [("X-GitHub-Api-Version", "2019-01-01")];
    let newer = [("X-GitHub-Api-Version", "2026-03-10")];
    // When REST requests with an invalid escape also carry an unsupported version or too large
    // a body, or use HEAD or POST under /api/v3/
    let request = async |method, path, headers: &[(&str, &str)], body| {
        send(&mut connect(s.addr).await, method, path, headers, body).await
    };
    let head = request(Method::HEAD, "/zen%ZZ", &[], b"").await;
    let cases = [
        (request(Method::GET, "/zen%ZZ", &unsupported, b"").await, ""),
        (
            request(Method::POST, "/repos/o/r/issues%G", &[], oversized).await,
            "2022-11-28",
        ),
        (
            request(Method::POST, "/api/v3/repos/o/r/issues%G", &newer, b"{}").await,
            "2026-03-10",
        ),
    ];
    // Then each answers GitHub's invalid request 400, with the version selected when it is valid
    assert_eq!(head.status, StatusCode::BAD_REQUEST);
    assert_eq!(head.header("x-github-api-version-selected"), "2022-11-28");
    for (answer, selected) in &cases {
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
        assert_eq!(answer.header("x-github-api-version-selected"), *selected);
        let body = answer.json();
        assert_eq!(body["status"], "400");
        assert!(body["message"].is_string());
        assert_eq!(
            body["documentation_url"],
            "https://developer.github.com/v3/"
        );
    }
}

#[tokio::test]
async fn the_api_version_header_selects_a_published_version() {
    let s = start().await;
    let default = get(s.addr, "/zen", &[]).await;
    assert_eq!(
        default.header("x-github-api-version-selected"),
        "2022-11-28"
    );
    let newer = get(s.addr, "/zen", &[("X-GitHub-Api-Version", "2026-03-10")]).await;
    assert_eq!(newer.status, StatusCode::OK);
    assert_eq!(newer.header("x-github-api-version-selected"), "2026-03-10");
    let unknown = get(s.addr, "/zen", &[("X-GitHub-Api-Version", "2019-01-01")]).await;
    assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
    assert_eq!(unknown.json()["status"], "400");
}

#[tokio::test]
async fn a_matching_if_none_match_answers_304() {
    // Given a first GET without gzip, which returns a strong ETag
    let s = start().await;
    let first = get(s.addr, "/zen", &[]).await;
    assert_eq!(first.status, StatusCode::OK);
    let tag = first.header("etag").to_owned();
    assert!(tag.starts_with('"'));
    // When the client sends it back
    let again = get(s.addr, "/zen", &[("If-None-Match", &tag)]).await;
    // Then the answer is 304 with no body and the same tag
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);
    assert!(again.body.is_empty());
    assert_eq!(again.header("etag"), tag);
    // Then another media type gets another tag
    let raw = get(
        s.addr,
        "/zen",
        &[
            ("Accept", "application/vnd.github.raw"),
            ("If-None-Match", &tag),
        ],
    )
    .await;
    assert_eq!(raw.status, StatusCode::OK);
    assert_ne!(raw.header("etag"), tag);
}

#[tokio::test]
async fn an_answer_that_reports_its_own_rate_limit_reset_keeps_it() {
    // Given a handler that reads the clock once and sets the reset of the counters in its body
    let s = start().await;

    // When that route and another one answer
    let own = get(s.addr, "/_test/own-reset", &[]).await;
    let other = get(s.addr, "/zen", &[]).await;

    // Then the first keeps its reset, with the other counters, and the second gets the server's
    assert_eq!(own.status, StatusCode::OK);
    assert_eq!(own.header("x-ratelimit-reset"), "42");
    assert_eq!(own.header("x-ratelimit-limit"), "60");
    assert_eq!(
        other.header("x-ratelimit-reset"),
        (Timestamp::SEED.unix() + 3600).to_string()
    );
}

#[tokio::test]
async fn every_api_answer_has_githubs_headers() {
    let s = start().await;
    for a in [
        get(s.addr, "/zen", &[]).await,
        get(s.addr, "/repos/o/r/pulls", &[]).await,
    ] {
        assert_ne!(a.header("x-github-request-id"), "");
        assert_eq!(a.header("x-github-media-type"), "github.v3; format=json");
        assert_eq!(a.header("x-ratelimit-limit"), "60");
        let remaining: u32 = a.header("x-ratelimit-remaining").parse().unwrap();
        assert!(remaining > 0);
        assert_eq!(
            a.header("x-ratelimit-reset"),
            (Timestamp::SEED.unix() + 3600).to_string()
        );
    }
}

#[tokio::test]
async fn the_api_v3_prefix_serves_the_same_api_with_its_own_urls() {
    let s = start().await;
    let plain = get(s.addr, "/", &[]).await.json();
    assert_eq!(plain["current_user_url"], "http://hubdouble.test/user");
    let v3 = get(s.addr, "/api/v3/", &[]).await.json();
    assert_eq!(v3["current_user_url"], "http://hubdouble.test/api/v3/user");
    assert_eq!(get(s.addr, "/api/v3/zen", &[]).await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_panicking_handler_answers_500_and_the_connection_stays_open() {
    let s = start().await;
    let mut conn = connect(s.addr).await;
    let failed = send(&mut conn, Method::GET, "/octocat", &[], b"").await;
    assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(failed.json()["status"], "500");
    let next = send(&mut conn, Method::GET, "/zen", &[], b"").await;
    assert_eq!(next.status, StatusCode::OK);
}

#[tokio::test]
async fn a_body_over_the_limit_answers_413() {
    let s = start().await;
    let mut conn = connect(s.addr).await;
    let a = send(&mut conn, Method::GET, "/zen", &[], &[b'x'; 100]).await;
    assert_eq!(a.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(a.json()["status"], "413");
}

#[tokio::test]
async fn a_request_without_a_handler_answers_without_reading_its_body() {
    // Given a server whose body limit is 64 bytes, and that has no handler for `POST /markdown`
    let s = start().await;

    // When a body over the limit is posted to a path that no operation serves, and to an
    // operation without a handler
    let unknown = send(
        &mut connect(s.addr).await,
        Method::POST,
        "/no/such/route",
        &[],
        &[b'x'; 100],
    )
    .await;
    let unserved = send(
        &mut connect(s.addr).await,
        Method::POST,
        "/markdown",
        &[],
        &[b'x'; 100],
    )
    .await;

    // Then each answers as it would with any body, 404 for the unknown path as GitHub does and
    // 501 for the operation, and not 413
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert_eq!(unserved.status, StatusCode::NOT_IMPLEMENTED);
}

#[tokio::test]
async fn a_fault_answers_before_the_body_is_read() {
    // Given a server whose body limit is 64 bytes, and a fault on `GET /zen`
    let s = start().await;
    let auth = ("authorization", "Bearer hubdouble-admin");
    let fault = send(
        &mut connect(s.addr).await,
        Method::POST,
        "/_hubdouble/faults",
        &[auth],
        br#"{"operation":"meta/get-zen","status":503}"#,
    )
    .await;
    assert!(fault.status.is_success(), "{}", fault.status);

    // When a body over the limit is sent to that operation
    let a = send(
        &mut connect(s.addr).await,
        Method::GET,
        "/zen",
        &[],
        &[b'x'; 100],
    )
    .await;

    // Then the fault answers, as it would with any body, and not 413
    assert_eq!(a.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn a_graphql_token_is_checked_before_the_body_is_read() {
    // Given a token that GitHub does not know and a GraphQL body over the limit
    let s = start().await;
    let stranger = [(
        "authorization",
        "token ghp_000000000000000000000000000000000000",
    )];
    // When the body is posted
    let a = send(
        &mut connect(s.addr).await,
        Method::POST,
        "/graphql",
        &stranger,
        &[b' '; 100],
    )
    .await;
    // Then the token answers first, as live GitHub answers it before a body error
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn graphql_paths_reach_the_graphql_endpoint() {
    let s = start().await;
    for path in ["/graphql", "/api/graphql", "/api/v3/graphql"] {
        let a = send(
            &mut connect(s.addr).await,
            Method::POST,
            path,
            &[],
            b"{not json",
        )
        .await;
        assert_eq!(a.status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(a.header("x-ratelimit-resource"), "graphql", "{path}");
    }
    assert_eq!(
        get(s.addr, "/graphql", &[]).await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn blobs_answer_head_and_ranges() {
    // Given a stored 10-byte blob
    let s = start().await;
    s.server
        .services()
        .store
        .update(|tx| {
            let blob = Blob {
                content_type: "text/plain".to_owned(),
                data: Bytes::from_static(b"0123456789"),
                link_key: None,
                cdn: false,
            };
            tx.table_mut::<Blobs>().insert("log-1".to_owned(), blob);
            Ok(())
        })
        .unwrap();
    let mut conn = connect(s.addr).await;
    // When the client asks for its size, for part of it and for a range past its end
    let head = send(&mut conn, Method::HEAD, "/_blobs/log-1", &[], b"").await;
    let slice = send(
        &mut conn,
        Method::GET,
        "/_blobs/log-1",
        &[("Range", "bytes=2-4")],
        b"",
    )
    .await;
    let past = send(
        &mut conn,
        Method::GET,
        "/_blobs/log-1",
        &[("Range", "bytes=20-")],
        b"",
    )
    .await;
    let missing = send(&mut conn, Method::GET, "/_blobs/none", &[], b"").await;
    // Then HEAD gives the length, a range gives 206 with that part, and past the end gives 416
    assert_eq!(head.status, StatusCode::OK);
    assert_eq!(head.header("content-length"), "10");
    assert!(head.body.is_empty());
    assert_eq!(slice.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(&slice.body[..], b"234");
    assert_eq!(slice.header("content-range"), "bytes 2-4/10");
    assert_eq!(past.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(past.header("content-range"), "bytes */10");
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_signed_blob_link_works_only_from_its_start_to_its_expiry() {
    // Given a link to a signed blob that starts 10 seconds and expires 60 seconds after now
    let s = start().await;
    let blob = Blob {
        content_type: "text/plain".to_owned(),
        data: Bytes::from_static(b"line\n"),
        link_key: Some("key".into()),
        cdn: false,
    };
    let (st, se) = (
        Timestamp::SEED.plus_seconds(10),
        Timestamp::SEED.plus_seconds(60),
    );
    let sig = blob.link_signature("log-1", Some(st), se).unwrap();
    s.server
        .services()
        .store
        .update(|tx| {
            tx.table_mut::<Blobs>().insert("log-1".to_owned(), blob);
            Ok(())
        })
        .unwrap();
    let time = |t: Timestamp| t.to_string().replace(':', "%3A");
    let link = format!(
        "/_blobs/log-1?se={}&sig={sig}&sp=r&st={}",
        time(se),
        time(st)
    );
    let moved = format!(
        "/_blobs/log-1?se={}&sig={sig}&sp=r&st={}",
        time(se),
        time(Timestamp::SEED)
    );
    // When it is read before its start, from its start, after its expiry, and with another start
    let early = get(s.addr, &link, &[]).await;
    s.clock.set(st);
    let started = get(s.addr, &link, &[]).await;
    let other_start = get(s.addr, &moved, &[]).await;
    s.clock.set(se.plus_seconds(1));
    let late = get(s.addr, &link, &[]).await;
    // Then only the read in its time frame answers the blob, and each refusal has Azure storage's status line
    assert_eq!(started.status, StatusCode::OK);
    assert_eq!(&started.body[..], b"line\n");
    for refused in [early, other_start, late] {
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(refused.header("x-ms-error-code"), "AuthenticationFailed");
        assert_eq!(
            refused.reason.as_ref().map(ReasonPhrase::as_bytes),
            Some(
                &b"Server failed to authenticate the request. Make sure the value of \
                   Authorization header is formed correctly including the signature."[..]
            )
        );
    }
}

#[tokio::test]
async fn shutdown_stops_the_server() {
    let s = start().await;
    assert_eq!(get(s.addr, "/zen", &[]).await.status, StatusCode::OK);
    s.stop.send(()).unwrap();
    s.task.await.unwrap();
    assert!(TcpStream::connect(s.addr).await.is_err());
}

#[derive(Clone, Default)]
struct EchoState {
    value: i64,
}

impl hubdouble_ext::ExtState for EchoState {
    fn restore_from(&mut self, seeded: &Self) {
        *self = seeded.clone();
    }
}

struct CommitGate {
    entered: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    committed: Arc<std::sync::atomic::AtomicBool>,
}

struct PrepareGate {
    entered: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

struct EchoExt {
    name: &'static str,
    seed_kinds: &'static [&'static str],
    store: Arc<hubdouble_ext::ExtStore<EchoState>>,
    github: Arc<dyn hubdouble_ext::GitHubCatalog>,
    ready: Arc<std::sync::atomic::AtomicBool>,
    gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    fail_reset: Arc<std::sync::atomic::AtomicBool>,
    panic_commit: Arc<std::sync::atomic::AtomicBool>,
    panic_load_seed: Arc<std::sync::atomic::AtomicBool>,
    query_catalog_on_commit: Arc<std::sync::atomic::AtomicBool>,
    query_catalog_on_handle: Arc<std::sync::atomic::AtomicBool>,
    catalog_repos_seen_on_commit: Arc<std::sync::atomic::AtomicUsize>,
    commit_gate: Option<Arc<CommitGate>>,
    prepare_gate: Option<Arc<PrepareGate>>,
    handler_dropped: Arc<std::sync::atomic::AtomicBool>,
    dropped_before_shutdown: Arc<std::sync::atomic::AtomicBool>,
    shutdown_called: Arc<std::sync::atomic::AtomicBool>,
}

impl hubdouble_ext::Extension for EchoExt {
    fn info(&self) -> hubdouble_ext::ExtensionInfo {
        hubdouble_ext::ExtensionInfo {
            name: self.name,
            description: "echo test extension",
            default_port: 8098,
            seed_kinds: self.seed_kinds,
            operations: &["echo/get"],
            expose_health_probes: true,
        }
    }

    fn readiness(&self) -> hubdouble_ext::Readiness {
        if self.ready.load(std::sync::atomic::Ordering::SeqCst) {
            hubdouble_ext::Readiness::Ready
        } else {
            hubdouble_ext::Readiness::NotReady {
                reason: "maintenance".to_owned(),
            }
        }
    }

    fn operation_id(&self, method: &Method, path: &str) -> &'static str {
        if *method == Method::GET && path == "/value" {
            "echo/get"
        } else {
            ""
        }
    }

    fn load_seed(
        &self,
        entries: Vec<hubdouble_ext::SeedEntry>,
        _ctx: &hubdouble_ext::ExtSeedCtx<'_>,
    ) -> Result<hubdouble_ext::SeedRollback, hubdouble_ext::ExtError> {
        assert!(
            !self
                .panic_load_seed
                .load(std::sync::atomic::Ordering::SeqCst),
            "simulated load_seed panic"
        );
        let mut state = EchoState::default();
        for entry in entries {
            if entry
                .body
                .get("fail")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return Err(hubdouble_ext::ExtError::seed(ApiError::unprocessable(
                    "echo seed failed",
                )));
            }
            if let Some(v) = entry.body.get("value").and_then(Value::as_i64) {
                state.value = v;
            }
        }
        let (prev_state, prev_snapshot) = self.store.replace_and_snapshot(state);
        let store = Arc::clone(&self.store);
        Ok(Box::new(move || {
            store.restore_snapshot(prev_state, prev_snapshot);
        }))
    }

    fn apply_admin_kind(
        &self,
        _kind: &str,
        body: Value,
        _ctx: &hubdouble_ext::ExtSeedCtx<'_>,
    ) -> Result<Value, hubdouble_ext::ExtError> {
        let v = body.get("value").and_then(Value::as_i64).unwrap_or(0);
        self.store.update(|s| {
            s.value = v;
            Ok::<_, hubdouble_ext::ExtError>(())
        })?;
        Ok(json!({ "value": v }))
    }

    fn prepare_reset(&self) -> Result<hubdouble_ext::ResetCommit, hubdouble_ext::ExtError> {
        if let Some(gate) = &self.prepare_gate {
            if let Some(tx) = gate.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = gate.release.lock().unwrap().take() {
                let _ = rx.recv();
            }
        }
        if self.fail_reset.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(hubdouble_ext::ExtError::admin(ApiError::internal(
                "reset refused",
            )));
        }
        let store = Arc::clone(&self.store);
        let github = Arc::clone(&self.github);
        let panic_commit = Arc::clone(&self.panic_commit);
        let query_catalog = Arc::clone(&self.query_catalog_on_commit);
        let catalog_repos_seen = Arc::clone(&self.catalog_repos_seen_on_commit);
        let commit_gate = self.commit_gate.clone();
        Ok(Box::new(move || {
            if query_catalog.load(std::sync::atomic::Ordering::SeqCst) {
                let count = github.repos().len();
                let _ = github.repo_by_id(1);
                catalog_repos_seen.store(count, std::sync::atomic::Ordering::SeqCst);
            }
            if let Some(gate) = commit_gate {
                if let Some(tx) = gate.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = gate.release.lock().unwrap().take() {
                    let _ = rx.recv();
                }
                store.reset();
                gate.committed
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                return;
            }
            assert!(
                !panic_commit.load(std::sync::atomic::Ordering::SeqCst),
                "simulated commit panic"
            );
            store.reset();
        }))
    }

    fn handle(
        &self,
        _req: hubdouble_ext::ExtRequest,
    ) -> hubdouble_ext::ExtFuture<hubdouble_ext::ExtReply> {
        if self
            .query_catalog_on_handle
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            let _catalog_count = self.github.repos().len();
        }
        let value = self
            .store
            .view(|s| Ok::<_, hubdouble_ext::ExtError>(s.value))
            .unwrap_or(0);
        let gate = self.gate.clone();
        let handler_dropped = Arc::clone(&self.handler_dropped);
        Box::pin(async move {
            struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
            impl Drop for DropFlag {
                fn drop(&mut self) {
                    self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let _flag = DropFlag(handler_dropped);
            if let Some((entered, release)) = gate {
                entered.notify_one();
                release.notified().await;
            }
            hubdouble_ext::ExtReply::json(StatusCode::OK, &json!({ "value": value }))
        })
    }

    fn handle_admin(
        &self,
        _req: hubdouble_ext::ExtAdminRequest,
    ) -> hubdouble_ext::ExtFuture<hubdouble_ext::ExtAdminResponse> {
        Box::pin(async { hubdouble_ext::admin_error_response(&ApiError::not_found()) })
    }

    fn shutdown(&self) -> hubdouble_ext::ExtFuture<()> {
        let called = Arc::clone(&self.shutdown_called);
        let handler_dropped = Arc::clone(&self.handler_dropped);
        let dropped_before = Arc::clone(&self.dropped_before_shutdown);
        Box::pin(async move {
            dropped_before.store(
                handler_dropped.load(std::sync::atomic::Ordering::SeqCst),
                std::sync::atomic::Ordering::SeqCst,
            );
            called.store(true, std::sync::atomic::Ordering::SeqCst);
        })
    }
}

struct EchoFactory {
    name: &'static str,
    seed_kinds: &'static [&'static str],
    ready: Arc<std::sync::atomic::AtomicBool>,
    gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    fail_reset: Arc<std::sync::atomic::AtomicBool>,
    panic_commit: Arc<std::sync::atomic::AtomicBool>,
    panic_load_seed: Arc<std::sync::atomic::AtomicBool>,
    query_catalog_on_commit: Arc<std::sync::atomic::AtomicBool>,
    query_catalog_on_handle: Arc<std::sync::atomic::AtomicBool>,
    catalog_repos_seen_on_commit: Arc<std::sync::atomic::AtomicUsize>,
    commit_gate: Option<Arc<CommitGate>>,
    prepare_gate: Option<Arc<PrepareGate>>,
    handler_dropped: Arc<std::sync::atomic::AtomicBool>,
    dropped_before_shutdown: Arc<std::sync::atomic::AtomicBool>,
    shutdown_called: Arc<std::sync::atomic::AtomicBool>,
}

impl EchoFactory {
    fn new(name: &'static str, seed_kinds: &'static [&'static str]) -> EchoFactory {
        EchoFactory {
            name,
            seed_kinds,
            ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            gate: None,
            fail_reset: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            panic_commit: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            panic_load_seed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            query_catalog_on_commit: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            query_catalog_on_handle: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            catalog_repos_seen_on_commit: Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX)),
            commit_gate: None,
            prepare_gate: None,
            handler_dropped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            dropped_before_shutdown: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            shutdown_called: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

impl hubdouble_ext::ExtensionFactory for EchoFactory {
    fn info(&self) -> hubdouble_ext::ExtensionInfo {
        hubdouble_ext::ExtensionInfo {
            name: self.name,
            description: "echo test extension",
            default_port: 8098,
            seed_kinds: self.seed_kinds,
            operations: &["echo/get"],
            expose_health_probes: true,
        }
    }

    fn build(
        &self,
        init: hubdouble_ext::ExtInit<'_>,
    ) -> Result<Arc<dyn hubdouble_ext::Extension>, hubdouble_ext::ExtError> {
        Ok(Arc::new(EchoExt {
            name: self.name,
            seed_kinds: self.seed_kinds,
            store: Arc::new(hubdouble_ext::ExtStore::new(EchoState::default())),
            github: init.github,
            ready: Arc::clone(&self.ready),
            gate: self.gate.clone(),
            fail_reset: Arc::clone(&self.fail_reset),
            panic_commit: Arc::clone(&self.panic_commit),
            panic_load_seed: Arc::clone(&self.panic_load_seed),
            query_catalog_on_commit: Arc::clone(&self.query_catalog_on_commit),
            query_catalog_on_handle: Arc::clone(&self.query_catalog_on_handle),
            catalog_repos_seen_on_commit: Arc::clone(&self.catalog_repos_seen_on_commit),
            commit_gate: self.commit_gate.clone(),
            prepare_gate: self.prepare_gate.clone(),
            handler_dropped: Arc::clone(&self.handler_dropped),
            dropped_before_shutdown: Arc::clone(&self.dropped_before_shutdown),
            shutdown_called: Arc::clone(&self.shutdown_called),
        }))
    }
}

#[tokio::test]
async fn mounted_extension_serves_on_its_own_listener_and_integrates_with_readyz_admin_and_shutdown()
 {
    use std::sync::atomic::Ordering;

    use hubdouble_ext::{ExtConfig, ExtensionFactory, ResolvedExtension};

    // Given a server with one mounted echo extension
    let echo = EchoFactory::new("echo", &["echo_value"]);
    let ready = Arc::clone(&echo.ready);
    let factory: Arc<dyn ExtensionFactory> = Arc::new(echo);
    let config = Config {
        addr: "127.0.0.1:0".parse().unwrap(),
        base_url: "http://hubdouble.test".to_owned(),
        ..Config::default()
    };
    let clock = Arc::new(ManualClock::new(Timestamp::SEED));
    let resolved = vec![ResolvedExtension {
        factory: Arc::clone(&factory),
        config: ExtConfig {
            name: "echo",
            addr: "127.0.0.1:0".parse().unwrap(),
            base_url: "http://127.0.0.1:0".to_owned(),
            seed: None,
            max_body_bytes: config.max_body_bytes,
        },
    }];
    let server = Server::start_with_extensions(
        config,
        clock,
        &|_| None,
        Registries::new(register),
        &[factory],
        resolved,
    )
    .unwrap();
    let listeners = server.bind_all().await.unwrap();
    let github_addr = listeners.github.local_addr().unwrap();
    let echo_addr = listeners.extensions[0].1.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let serving = server.clone();
    let task = tokio::spawn(async move {
        serving
            .serve_all(listeners, async {
                let _ = stopped.await;
            })
            .await;
    });

    // When both listeners are queried and readyz reflects the extension
    assert_eq!(
        get(github_addr, "/readyz", &[]).await.status,
        StatusCode::OK
    );
    let initial = get(echo_addr, "/value", &[]).await;
    assert_eq!(initial.status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&initial.body).unwrap(),
        json!({ "value": 0 })
    );

    // When readiness flips to false on the extension
    ready.store(false, Ordering::SeqCst);
    assert_eq!(
        get(github_addr, "/readyz", &[]).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        get(echo_addr, "/readyz", &[]).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );

    // When admin lists extensions and checks unified log
    let auth = ("authorization", "Bearer hubdouble-admin");
    let exts = get(github_addr, "/_hubdouble/extensions", &[auth]).await;
    assert_eq!(exts.status, StatusCode::OK);
    let list: Value = serde_json::from_slice(&exts.body).unwrap();
    assert_eq!(list[0]["name"], "echo");
    assert_eq!(list[0]["enabled"], true);

    let log = get(github_addr, "/_hubdouble/log", &[auth]).await;
    let log_json: Value = serde_json::from_slice(&log.body).unwrap();
    assert!(
        log_json["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["service"] == "echo" && e["path"] == "/value")
    );

    // When shutdown fires, both listeners stop accepting
    stop.send(()).unwrap();
    task.await.unwrap();
    assert!(TcpStream::connect(github_addr).await.is_err());
    assert!(TcpStream::connect(echo_addr).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn extension_listener_drains_inflight_request_on_shutdown() {
    use std::sync::atomic::Ordering;

    use hubdouble_ext::{ExtConfig, ExtensionFactory, ResolvedExtension};

    // Given an extension handler gated by Notify channels so a request stays in-flight during shutdown
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut echo = EchoFactory::new("echo", &["echo_value"]);
    echo.gate = Some((Arc::clone(&entered), Arc::clone(&release)));
    let shutdown_called = Arc::clone(&echo.shutdown_called);
    let factory: Arc<dyn ExtensionFactory> = Arc::new(echo);
    let config = Config {
        addr: "127.0.0.1:0".parse().unwrap(),
        shutdown_grace: Duration::from_secs(5),
        ..Config::default()
    };
    let resolved = vec![ResolvedExtension {
        factory: Arc::clone(&factory),
        config: ExtConfig {
            name: "echo",
            addr: "127.0.0.1:0".parse().unwrap(),
            base_url: "http://127.0.0.1:0".to_owned(),
            seed: None,
            max_body_bytes: config.max_body_bytes,
        },
    }];
    let server = Server::start_with_extensions(
        config,
        Arc::new(ManualClock::new(Timestamp::SEED)),
        &|_| None,
        Registries::new(register),
        &[factory],
        resolved,
    )
    .unwrap();
    let listeners = server.bind_all().await.unwrap();
    let echo_addr = listeners.extensions[0].1.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let (shutdown_seen_tx, shutdown_seen_rx) = oneshot::channel::<()>();
    let serving = server.clone();
    let server_task = tokio::spawn(async move {
        serving
            .serve_all(listeners, async {
                let _ = stopped.await;
                let _ = shutdown_seen_tx.send(());
            })
            .await;
    });

    // When a request is in-flight on the extension listener and shutdown triggers
    let req_task = tokio::spawn(async move { get(echo_addr, "/value", &[]).await });
    entered.notified().await;
    stop.send(()).unwrap();
    shutdown_seen_rx.await.unwrap();
    tokio::time::advance(Duration::from_secs(1)).await;

    // Then serve_all remains pending until the in-flight request is released
    assert!(!server_task.is_finished());
    assert!(!req_task.is_finished());
    assert!(!shutdown_called.load(Ordering::SeqCst));

    // When the blocked handler is released, the request completes with 200 OK and serve_all finishes
    tokio::time::resume();
    release.notify_one();
    let reply = req_task.await.unwrap();
    assert_eq!(reply.status, StatusCode::OK);
    server_task.await.unwrap();
    assert!(shutdown_called.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn extension_handler_outliving_shutdown_grace_is_aborted_before_shutdown_hook() {
    use std::sync::atomic::Ordering;

    use hubdouble_ext::{ExtConfig, ExtensionFactory, ResolvedExtension};

    // Given a blocked extension handler that never finishes before shutdown_grace
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut echo = EchoFactory::new("echo", &["echo_value"]);
    echo.gate = Some((Arc::clone(&entered), Arc::clone(&release)));
    let handler_dropped = Arc::clone(&echo.handler_dropped);
    let dropped_before_shutdown = Arc::clone(&echo.dropped_before_shutdown);
    let shutdown_called = Arc::clone(&echo.shutdown_called);
    let factory: Arc<dyn ExtensionFactory> = Arc::new(echo);
    let config = Config {
        addr: "127.0.0.1:0".parse().unwrap(),
        shutdown_grace: Duration::from_millis(50),
        ..Config::default()
    };
    let resolved = vec![ResolvedExtension {
        factory: Arc::clone(&factory),
        config: ExtConfig {
            name: "echo",
            addr: "127.0.0.1:0".parse().unwrap(),
            base_url: "http://127.0.0.1:0".to_owned(),
            seed: None,
            max_body_bytes: config.max_body_bytes,
        },
    }];
    let server = Server::start_with_extensions(
        config,
        Arc::new(ManualClock::new(Timestamp::SEED)),
        &|_| None,
        Registries::new(register),
        &[factory],
        resolved,
    )
    .unwrap();
    let listeners = server.bind_all().await.unwrap();
    let echo_addr = listeners.extensions[0].1.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let (shutdown_seen_tx, shutdown_seen_rx) = oneshot::channel::<()>();
    let serving = server.clone();
    let server_task = tokio::spawn(async move {
        serving
            .serve_all(listeners, async {
                let _ = stopped.await;
                let _ = shutdown_seen_tx.send(());
            })
            .await;
    });

    // When a request blocks inside the handler and the grace deadline expires
    let req_task = tokio::spawn(async move {
        let stream = TcpStream::connect(echo_addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .method(Method::GET)
            .uri("/value")
            .header("host", "hubdouble.test")
            .body(Full::new(Bytes::new()))
            .unwrap();
        sender.send_request(req).await
    });
    entered.notified().await;
    stop.send(()).unwrap();
    shutdown_seen_rx.await.unwrap();
    tokio::time::advance(Duration::from_millis(100)).await;
    server_task.await.unwrap();

    // Then the lingering handler task was aborted and dropped before Extension::shutdown ran
    assert!(shutdown_called.load(Ordering::SeqCst));
    assert!(handler_dropped.load(Ordering::SeqCst));
    assert!(dropped_before_shutdown.load(Ordering::SeqCst));
    assert!(req_task.await.unwrap().is_err());
}

fn echo_resolved(
    factory: &Arc<dyn hubdouble_ext::ExtensionFactory>,
    name: &'static str,
    max_body_bytes: usize,
) -> hubdouble_ext::ResolvedExtension {
    hubdouble_ext::ResolvedExtension {
        factory: Arc::clone(factory),
        config: hubdouble_ext::ExtConfig {
            name,
            addr: "127.0.0.1:0".parse().unwrap(),
            base_url: "http://127.0.0.1:0".to_owned(),
            seed: None,
            max_body_bytes,
        },
    }
}

fn insert_test_user(server: &Server, id: i64, login: &str) {
    server
        .services()
        .store
        .update(|tx| {
            tx.table_mut::<hubdouble_store::Accounts>()
                .insert(hubdouble_model::Account {
                    id,
                    node_id: format!("U_{id}"),
                    login: login.to_owned(),
                    kind: hubdouble_model::AccountKind::User,
                    name: None,
                    email: None,
                    company: None,
                    blog: None,
                    location: None,
                    bio: None,
                    twitter_username: None,
                    description: None,
                    site_admin: false,
                    sso_enforced: false,
                    verified_email: true,
                    app_id: None,
                    created_at: Timestamp::SEED,
                    updated_at: Timestamp::SEED,
                })?;
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn failed_extension_prepare_reset_leaves_github_and_earlier_extensions_unchanged() {
    use std::sync::atomic::Ordering;

    use hubdouble_ext::ExtensionFactory;

    // Given two mounted extensions where the second refuses reset
    let first = EchoFactory::new("first", &["first_value"]);
    let second = EchoFactory::new("second", &["second_value"]);
    let fail_second = Arc::clone(&second.fail_reset);
    let factories: Vec<Arc<dyn ExtensionFactory>> = vec![Arc::new(first), Arc::new(second)];
    let config = Config {
        addr: "127.0.0.1:0".parse().unwrap(),
        ..Config::default()
    };
    let resolved = vec![
        echo_resolved(&factories[0], "first", config.max_body_bytes),
        echo_resolved(&factories[1], "second", config.max_body_bytes),
    ];
    let server = Server::start_with_extensions(
        config,
        Arc::new(ManualClock::new(Timestamp::SEED)),
        &|_| None,
        Registries::new(register),
        &factories,
        resolved,
    )
    .unwrap();
    let listeners = server.bind_all().await.unwrap();
    let github_addr = listeners.github.local_addr().unwrap();
    let first_addr = listeners.extensions[0].1.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let serving = server.clone();
    let task = tokio::spawn(async move {
        serving
            .serve_all(listeners, async {
                let _ = stopped.await;
            })
            .await;
    });
    let auth = ("authorization", "Bearer hubdouble-admin");

    // When mutating the first extension and GitHub store, then triggering a failing unified reset
    assert_eq!(
        send(
            &mut connect(github_addr).await,
            Method::POST,
            "/_hubdouble/first_value",
            &[auth],
            br#"{"value":42}"#,
        )
        .await
        .status,
        StatusCode::CREATED
    );
    insert_test_user(&server, 900, "kept-after-failed-reset");
    fail_second.store(true, Ordering::SeqCst);
    let reset = send(
        &mut connect(github_addr).await,
        Method::POST,
        "/_hubdouble/reset",
        &[auth],
        b"",
    )
    .await;
    assert_eq!(reset.status, StatusCode::INTERNAL_SERVER_ERROR);

    // Then neither GitHub state nor the first extension was reset
    let first_val = get(first_addr, "/value", &[]).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&first_val.body).unwrap(),
        json!({ "value": 42 })
    );
    let user_kept = server
        .services()
        .store
        .view(|tx| {
            Ok(tx
                .table::<hubdouble_store::Accounts>()
                .by_login("kept-after-failed-reset")
                .is_some())
        })
        .unwrap();
    assert!(user_kept);

    stop.send(()).unwrap();
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn extension_h2c_handler_outliving_shutdown_grace_is_aborted_before_shutdown_hook() {
    use std::sync::atomic::Ordering;

    use hubdouble_ext::ExtensionFactory;

    // Given a blocked extension handler served over h2c that never finishes before shutdown_grace
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut echo = EchoFactory::new("echo", &["echo_value"]);
    echo.gate = Some((Arc::clone(&entered), Arc::clone(&release)));
    let handler_dropped = Arc::clone(&echo.handler_dropped);
    let dropped_before_shutdown = Arc::clone(&echo.dropped_before_shutdown);
    let shutdown_called = Arc::clone(&echo.shutdown_called);
    let factory: Arc<dyn ExtensionFactory> = Arc::new(echo);
    let config = Config {
        addr: "127.0.0.1:0".parse().unwrap(),
        shutdown_grace: Duration::from_millis(50),
        ..Config::default()
    };
    let resolved = vec![echo_resolved(&factory, "echo", config.max_body_bytes)];
    let server = Server::start_with_extensions(
        config,
        Arc::new(ManualClock::new(Timestamp::SEED)),
        &|_| None,
        Registries::new(register),
        &[factory],
        resolved,
    )
    .unwrap();
    let listeners = server.bind_all().await.unwrap();
    let echo_addr = listeners.extensions[0].1.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let (shutdown_seen_tx, shutdown_seen_rx) = oneshot::channel::<()>();
    let serving = server.clone();
    let server_task = tokio::spawn(async move {
        serving
            .serve_all(listeners, async {
                let _ = stopped.await;
                let _ = shutdown_seen_tx.send(());
            })
            .await;
    });

    // When an h2c request blocks inside the handler and the grace deadline expires
    let req_task = tokio::spawn(async move {
        let stream = TcpStream::connect(echo_addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http2::handshake(
            hyper_util::rt::TokioExecutor::new(),
            TokioIo::new(stream),
        )
        .await
        .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .method(Method::GET)
            .uri("http://hubdouble.test/value")
            .body(Full::new(Bytes::new()))
            .unwrap();
        sender.send_request(req).await
    });
    entered.notified().await;
    stop.send(()).unwrap();
    shutdown_seen_rx.await.unwrap();
    tokio::time::advance(Duration::from_millis(100)).await;
    server_task.await.unwrap();

    // Then the lingering HTTP/2 stream handler was aborted and dropped before Extension::shutdown ran
    assert!(shutdown_called.load(Ordering::SeqCst));
    assert!(handler_dropped.load(Ordering::SeqCst));
    assert!(dropped_before_shutdown.load(Ordering::SeqCst));
    assert!(req_task.await.unwrap().is_err());
}

async fn start_single_echo_server(
    echo: EchoFactory,
) -> (
    Server,
    SocketAddr,
    SocketAddr,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    use hubdouble_ext::ExtensionFactory;

    let factory: Arc<dyn ExtensionFactory> = Arc::new(echo);
    let config = Config {
        addr: "127.0.0.1:0".parse().unwrap(),
        ..Config::default()
    };
    let resolved = vec![echo_resolved(&factory, "echo", config.max_body_bytes)];
    let server = Server::start_with_extensions(
        config,
        Arc::new(ManualClock::new(Timestamp::SEED)),
        &|_| None,
        Registries::new(register),
        &[factory],
        resolved,
    )
    .unwrap();
    let listeners = server.bind_all().await.unwrap();
    let github_addr = listeners.github.local_addr().unwrap();
    let echo_addr = listeners.extensions[0].1.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let serving = server.clone();
    let server_task = tokio::spawn(async move {
        serving
            .serve_all(listeners, async {
                let _ = stopped.await;
            })
            .await;
    });
    (server, github_addr, echo_addr, stop, server_task)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn unified_reset_holds_github_write_lock_until_extension_commit_finishes() {
    use std::sync::atomic::Ordering;

    // Given an extension whose reset commit pauses on a channel barrier
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let committed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut echo = EchoFactory::new("echo", &["echo_value"]);
    echo.commit_gate = Some(Arc::new(CommitGate {
        entered: std::sync::Mutex::new(Some(entered_tx)),
        release: std::sync::Mutex::new(Some(release_rx)),
        committed: Arc::clone(&committed),
    }));
    let (server, github_addr, echo_addr, stop, server_task) = start_single_echo_server(echo).await;
    let auth = ("authorization", "Bearer hubdouble-admin");

    // When mutating both GitHub and the extension, then pausing mid-commit during unified reset
    assert_eq!(
        send(
            &mut connect(github_addr).await,
            Method::POST,
            "/_hubdouble/echo_value",
            &[auth],
            br#"{"value":42}"#,
        )
        .await
        .status,
        StatusCode::CREATED
    );
    insert_test_user(&server, 901, "pre-reset-user");
    let reset_task = tokio::spawn(async move {
        send(
            &mut connect(github_addr).await,
            Method::POST,
            "/_hubdouble/reset",
            &[auth],
            b"",
        )
        .await
    });
    tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
        .await
        .unwrap();

    // Then GitHub's store read waits until the extension commit completes
    let reader_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (reader_started_tx, reader_started_rx) = tokio::sync::oneshot::channel();
    let store = server.services().store.clone();
    let committed_view = Arc::clone(&committed);
    let reader_done_bg = Arc::clone(&reader_done);
    let reader_task = tokio::task::spawn_blocking(move || {
        let _ = reader_started_tx.send(());
        let user_present = store
            .view(|tx| {
                Ok(tx
                    .table::<hubdouble_store::Accounts>()
                    .by_login("pre-reset-user")
                    .is_some())
            })
            .unwrap();
        let ext_committed = committed_view.load(Ordering::SeqCst);
        reader_done_bg.store(true, Ordering::SeqCst);
        (user_present, ext_committed)
    });
    reader_started_rx.await.unwrap();
    let mid_ext = get(echo_addr, "/value", &[]).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&mid_ext.body).unwrap(),
        json!({ "value": 42 })
    );
    assert!(!reader_done.load(Ordering::SeqCst));

    release_tx.send(()).unwrap();
    let (user_present, ext_committed) = reader_task.await.unwrap();
    assert!(!user_present);
    assert!(ext_committed);
    assert_eq!(reset_task.await.unwrap().status, StatusCode::NO_CONTENT);
    let post_ext = get(echo_addr, "/value", &[]).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&post_ext.body).unwrap(),
        json!({ "value": 0 })
    );

    stop.send(()).unwrap();
    server_task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn an_extension_reset_keeps_the_server_serving_while_its_commit_runs() {
    use std::sync::atomic::Ordering;

    // Given an extension whose reset commit pauses on a channel barrier, on a single worker
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let committed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut echo = EchoFactory::new("echo", &["echo_value"]);
    echo.commit_gate = Some(Arc::new(CommitGate {
        entered: std::sync::Mutex::new(Some(entered_tx)),
        release: std::sync::Mutex::new(Some(release_rx)),
        committed: Arc::clone(&committed),
    }));
    let (_server, github_addr, echo_addr, stop, server_task) = start_single_echo_server(echo).await;
    let auth = ("authorization", "Bearer hubdouble-admin");
    assert_eq!(
        send(
            &mut connect(github_addr).await,
            Method::POST,
            "/_hubdouble/echo_value",
            &[auth],
            br#"{"value":42}"#,
        )
        .await
        .status,
        StatusCode::CREATED
    );

    // When the extension alone is reset and its commit pauses
    let reset_task = tokio::spawn(async move {
        send(
            &mut connect(github_addr).await,
            Method::POST,
            "/_hubdouble/extensions/echo/reset",
            &[auth],
            b"",
        )
        .await
    });
    tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
        .await
        .unwrap();

    // Then the extension's listener still answers, with the state from before the commit
    let mid_ext = get(echo_addr, "/value", &[]).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&mid_ext.body).unwrap(),
        json!({ "value": 42 })
    );
    assert!(!committed.load(Ordering::SeqCst));

    // And once released the reset answers 204 and the extension holds its seeded state
    release_tx.send(()).unwrap();
    assert_eq!(reset_task.await.unwrap().status, StatusCode::NO_CONTENT);
    assert!(committed.load(Ordering::SeqCst));
    let post_ext = get(echo_addr, "/value", &[]).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&post_ext.body).unwrap(),
        json!({ "value": 0 })
    );

    stop.send(()).unwrap();
    server_task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn an_extension_reset_keeps_the_server_serving_while_it_prepares() {
    // Given an extension whose prepare_reset pauses on a channel barrier, on a single worker
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let mut echo = EchoFactory::new("echo", &["echo_value"]);
    echo.prepare_gate = Some(Arc::new(PrepareGate {
        entered: std::sync::Mutex::new(Some(entered_tx)),
        release: std::sync::Mutex::new(Some(release_rx)),
    }));
    let (_server, github_addr, echo_addr, stop, server_task) = start_single_echo_server(echo).await;
    let auth = ("authorization", "Bearer hubdouble-admin");
    assert_eq!(
        send(
            &mut connect(github_addr).await,
            Method::POST,
            "/_hubdouble/echo_value",
            &[auth],
            br#"{"value":42}"#,
        )
        .await
        .status,
        StatusCode::CREATED
    );

    // When the extension alone is reset and its prepare_reset pauses
    let reset_task = tokio::spawn(async move {
        send(
            &mut connect(github_addr).await,
            Method::POST,
            "/_hubdouble/extensions/echo/reset",
            &[auth],
            b"",
        )
        .await
    });
    tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
        .await
        .unwrap();

    // Then the extension's listener still answers, with the state from before the reset
    let mid_ext = get(echo_addr, "/value", &[]).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&mid_ext.body).unwrap(),
        json!({ "value": 42 })
    );

    // And once released the reset answers 204 and the extension holds its seeded state
    release_tx.send(()).unwrap();
    assert_eq!(reset_task.await.unwrap().status, StatusCode::NO_CONTENT);
    let post_ext = get(echo_addr, "/value", &[]).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&post_ext.body).unwrap(),
        json!({ "value": 0 })
    );

    stop.send(()).unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn panicking_extension_reset_commit_returns_500() {
    use std::sync::atomic::Ordering;

    use hubdouble_ext::ExtensionFactory;

    // Given a mounted extension whose ResetCommit closure panics
    let echo = EchoFactory::new("echo", &["echo_value"]);
    let panic_commit = Arc::clone(&echo.panic_commit);
    let factory: Arc<dyn ExtensionFactory> = Arc::new(echo);
    let config = Config {
        addr: "127.0.0.1:0".parse().unwrap(),
        ..Config::default()
    };
    let resolved = vec![echo_resolved(&factory, "echo", config.max_body_bytes)];
    let server = Server::start_with_extensions(
        config,
        Arc::new(ManualClock::new(Timestamp::SEED)),
        &|_| None,
        Registries::new(register),
        &[factory],
        resolved,
    )
    .unwrap();
    let listeners = server.bind_all().await.unwrap();
    let github_addr = listeners.github.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let serving = server.clone();
    let server_task = tokio::spawn(async move {
        serving
            .serve_all(listeners, async {
                let _ = stopped.await;
            })
            .await;
    });
    let auth = ("authorization", "Bearer hubdouble-admin");

    // When unified reset triggers the panicking commit
    panic_commit.store(true, Ordering::SeqCst);
    let reset = send(
        &mut connect(github_addr).await,
        Method::POST,
        "/_hubdouble/reset",
        &[auth],
        b"",
    )
    .await;

    // Then the reset endpoint reports 500 instead of 204
    assert_eq!(reset.status, StatusCode::INTERNAL_SERVER_ERROR);

    stop.send(()).unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn task_group_aborted_before_first_poll_drops_future_and_unblocks_wait_empty() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    // Given a TaskGroup with a spawned future that has not been polled yet
    let group = crate::TaskGroup::default();
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = DropFlag(Arc::clone(&dropped));
    group.spawn(async move {
        let _keep = flag;
        std::future::pending::<()>().await;
    });

    // When aborting immediately before yielding so the task never receives a first poll
    group.close_and_abort_all();
    group.wait_empty().await;

    // Then wait_empty completes without hanging and the unpolled future was dropped first
    assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn extension_querying_github_catalog_during_reset_commit_does_not_deadlock() {
    use std::sync::atomic::Ordering;

    // Given an extension that queries its factory-supplied GitHubCatalog inside ResetCommit
    let echo = EchoFactory::new("echo", &["echo_value"]);
    echo.query_catalog_on_commit.store(true, Ordering::SeqCst);
    let repos_seen = Arc::clone(&echo.catalog_repos_seen_on_commit);
    let (_server, github_addr, _echo_addr, stop, server_task) =
        start_single_echo_server(echo).await;
    let auth = ("authorization", "Bearer hubdouble-admin");

    // When unified reset runs while GitHub's store write lock is held
    let reset = send(
        &mut connect(github_addr).await,
        Method::POST,
        "/_hubdouble/reset",
        &[auth],
        b"",
    )
    .await;

    // Then the reset succeeds without deadlocking and reads the restored GitHub catalog
    assert_eq!(reset.status, StatusCode::NO_CONTENT);
    assert_eq!(repos_seen.load(Ordering::SeqCst), 0);

    stop.send(()).unwrap();
    server_task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_catalog_lookup_before_ext_store_and_unified_reset_do_not_deadlock() {
    use std::sync::atomic::Ordering;

    // Given a mounted extension whose handler follows GitHubCatalog -> ExtStore lock order
    let echo = EchoFactory::new("echo", &["echo_value"]);
    echo.query_catalog_on_handle.store(true, Ordering::SeqCst);
    let (_server, github_addr, echo_addr, stop, server_task) = start_single_echo_server(echo).await;
    let auth = ("authorization", "Bearer hubdouble-admin");

    // When concurrent extension requests and unified resets run simultaneously across threads
    let mut handles = Vec::new();
    for _ in 0..4 {
        handles.push(tokio::spawn(async move {
            for _ in 0..25 {
                let resp = get(echo_addr, "/value", &[]).await;
                assert_eq!(resp.status, StatusCode::OK);
            }
        }));
    }
    let resetter = tokio::spawn(async move {
        for _ in 0..25 {
            let resp = send(
                &mut connect(github_addr).await,
                Method::POST,
                "/_hubdouble/reset",
                &[auth],
                b"",
            )
            .await;
            assert_eq!(resp.status, StatusCode::NO_CONTENT);
        }
    });

    // Then every request and reset completes cleanly without deadlocking
    for h in handles {
        h.await.unwrap();
    }
    resetter.await.unwrap();

    stop.send(()).unwrap();
    server_task.await.unwrap();
}

struct DropSignalClock {
    inner: ManualClock,
    on_drop: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl DropSignalClock {
    fn new(on_drop: tokio::sync::oneshot::Sender<()>) -> Self {
        Self {
            inner: ManualClock::new(Timestamp::SEED),
            on_drop: parking_lot::Mutex::new(Some(on_drop)),
        }
    }
}

impl hubdouble_model::Clock for DropSignalClock {
    fn now(&self) -> Timestamp {
        self.inner.now()
    }
}

impl Drop for DropSignalClock {
    fn drop(&mut self) {
        if let Some(tx) = self.on_drop.get_mut().take() {
            let _ = tx.send(());
        }
    }
}

#[tokio::test]
async fn panicking_extension_load_seed_fails_startup_and_stops_webhook_tasks() {
    use std::sync::atomic::Ordering;

    use hubdouble_ext::ExtensionFactory;

    // Given an extension whose load_seed panics during startup seeding
    let echo = EchoFactory::new("echo", &["echo_value"]);
    echo.panic_load_seed.store(true, Ordering::SeqCst);
    let factory: Arc<dyn ExtensionFactory> = Arc::new(echo);
    let config = Config {
        addr: "127.0.0.1:0".parse().unwrap(),
        ..Config::default()
    };
    let resolved = vec![echo_resolved(&factory, "echo", config.max_body_bytes)];
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
    let clock: Arc<dyn hubdouble_model::Clock> = Arc::new(DropSignalClock::new(dropped_tx));

    // When starting the server with that extension
    let Err(err) = Server::start_with_extensions(
        config,
        clock,
        &|_| None,
        Registries::new(register),
        &[factory],
        resolved,
    ) else {
        panic!("expected startup to fail when load_seed panics");
    };

    // Then startup fails with 500 and aborts background webhook tasks so clock/store are released
    assert!(matches!(err, crate::ServerError::Seed(api) if api.status == 500));
    dropped_rx.await.unwrap();
}

#[tokio::test]
async fn occupied_extension_port_bind_failure_releases_webhook_tasks_when_server_drops() {
    use hubdouble_ext::{ExtConfig, ExtensionFactory, ResolvedExtension};

    // Given an already-occupied TCP port assigned to a mounted extension
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let occupied_addr = occupied.local_addr().unwrap();
    let factory: Arc<dyn ExtensionFactory> = Arc::new(EchoFactory::new("echo", &["echo_value"]));
    let config = Config {
        addr: "127.0.0.1:0".parse().unwrap(),
        ..Config::default()
    };
    let resolved = vec![ResolvedExtension {
        factory: Arc::clone(&factory),
        config: ExtConfig {
            name: "echo",
            addr: occupied_addr,
            base_url: format!("http://{occupied_addr}"),
            seed: None,
            max_body_bytes: config.max_body_bytes,
        },
    }];
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
    let clock: Arc<dyn hubdouble_model::Clock> = Arc::new(DropSignalClock::new(dropped_tx));
    let server = Server::start_with_extensions(
        config,
        clock,
        &|_| None,
        Registries::new(register),
        &[factory],
        resolved,
    )
    .unwrap();

    // When binding all listeners fails on the occupied extension port and the server is dropped
    let Err(err) = server.bind_all().await else {
        panic!("expected bind_all to fail on an occupied extension port");
    };
    drop(server);

    // Then bind fails for the occupied address and dropping the server stops webhook tasks
    assert!(matches!(err, crate::ServerError::Bind { addr, .. } if addr == occupied_addr));
    dropped_rx.await.unwrap();
    drop(occupied);
}
