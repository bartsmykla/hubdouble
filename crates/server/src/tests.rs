use std::net::SocketAddr;
use std::sync::Arc;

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
    let a = send(&mut conn, Method::POST, "/markdown", &[], &[b'x'; 100]).await;
    assert_eq!(a.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(a.json()["status"], "413");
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

struct EchoExt {
    store: hubdouble_ext::ExtStore<EchoState>,
    ready: Arc<std::sync::atomic::AtomicBool>,
    gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    shutdown_called: Arc<std::sync::atomic::AtomicBool>,
}

impl hubdouble_ext::Extension for EchoExt {
    fn info(&self) -> hubdouble_ext::ExtensionInfo {
        hubdouble_ext::ExtensionInfo {
            name: "echo",
            description: "echo test extension",
            default_port: 8098,
            seed_kinds: &["echo_value"],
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
    ) -> Result<(), hubdouble_ext::ExtError> {
        let mut state = EchoState::default();
        for entry in entries {
            if let Some(v) = entry.body.get("value").and_then(Value::as_i64) {
                state.value = v;
            }
        }
        self.store.replace_and_snapshot(state);
        Ok(())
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

    fn reset(&self) -> Result<(), hubdouble_ext::ExtError> {
        self.store.reset();
        Ok(())
    }

    fn handle(
        &self,
        _req: hubdouble_ext::ExtRequest,
    ) -> hubdouble_ext::ExtFuture<hubdouble_ext::ExtReply> {
        let value = self
            .store
            .view(|s| Ok::<_, hubdouble_ext::ExtError>(s.value))
            .unwrap_or(0);
        let gate = self.gate.clone();
        Box::pin(async move {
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
        Box::pin(async move {
            called.store(true, std::sync::atomic::Ordering::SeqCst);
        })
    }
}

struct EchoFactory {
    ready: Arc<std::sync::atomic::AtomicBool>,
    gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    shutdown_called: Arc<std::sync::atomic::AtomicBool>,
}

impl hubdouble_ext::ExtensionFactory for EchoFactory {
    fn info(&self) -> hubdouble_ext::ExtensionInfo {
        hubdouble_ext::ExtensionInfo {
            name: "echo",
            description: "echo test extension",
            default_port: 8098,
            seed_kinds: &["echo_value"],
            operations: &["echo/get"],
            expose_health_probes: true,
        }
    }

    fn build(
        &self,
        _init: hubdouble_ext::ExtInit<'_>,
    ) -> Result<Arc<dyn hubdouble_ext::Extension>, hubdouble_ext::ExtError> {
        Ok(Arc::new(EchoExt {
            store: hubdouble_ext::ExtStore::new(EchoState::default()),
            ready: Arc::clone(&self.ready),
            gate: self.gate.clone(),
            shutdown_called: Arc::clone(&self.shutdown_called),
        }))
    }
}

#[tokio::test]
async fn mounted_extension_serves_on_its_own_listener_and_integrates_with_readyz_admin_and_shutdown()
 {
    use std::sync::atomic::{AtomicBool, Ordering};

    use hubdouble_ext::{ExtConfig, ExtensionFactory, ResolvedExtension};

    // Given a server with one mounted echo extension
    let ready = Arc::new(AtomicBool::new(true));
    let factory: Arc<dyn ExtensionFactory> = Arc::new(EchoFactory {
        ready: Arc::clone(&ready),
        gate: None,
        shutdown_called: Arc::new(AtomicBool::new(false)),
    });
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

#[tokio::test]
async fn extension_listener_drains_inflight_request_on_shutdown() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use hubdouble_ext::{ExtConfig, ExtensionFactory, ResolvedExtension};

    // Given an extension handler gated by Notify channels so a request stays in-flight during shutdown
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let shutdown_called = Arc::new(AtomicBool::new(false));
    let factory: Arc<dyn ExtensionFactory> = Arc::new(EchoFactory {
        ready: Arc::new(AtomicBool::new(true)),
        gate: Some((Arc::clone(&entered), Arc::clone(&release))),
        shutdown_called: Arc::clone(&shutdown_called),
    });
    let config = Config {
        addr: "127.0.0.1:0".parse().unwrap(),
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
    while TcpStream::connect(echo_addr).await.is_ok() {
        tokio::task::yield_now().await;
    }
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    // Then serve_all remains pending until the in-flight request is released
    assert!(!server_task.is_finished());
    assert!(!req_task.is_finished());
    assert!(!shutdown_called.load(Ordering::SeqCst));

    // When the blocked handler is released, the request completes with 200 OK and serve_all finishes
    release.notify_one();
    let reply = req_task.await.unwrap();
    assert_eq!(reply.status, StatusCode::OK);
    server_task.await.unwrap();
    assert!(shutdown_called.load(Ordering::SeqCst));
}
