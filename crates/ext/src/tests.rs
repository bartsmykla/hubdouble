use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt as _;
use hubdouble_model::{ApiError, ManualClock, Timestamp};
use serde_json::{Value, json};

use crate::{
    EmptyGitHubCatalog, ExtAdminRequest, ExtAdminResponse, ExtBody, ExtConfig, ExtError, ExtFuture,
    ExtInit, ExtLog, ExtReply, ExtRequest, ExtSeedCtx, ExtState, ExtStore, Extension,
    ExtensionFactory, ExtensionInfo, FaultQuery, FaultSpec, FaultTable, LogGone, MountedExtension,
    Query, Readiness, ResetCommit, ResolvedExtension, SeedEntry, SeedRollback,
    admin_error_response, admin_json_response, expand_env, html_escape, resolve_extensions,
};

#[derive(Clone, Default)]
struct DummyState {
    items: Vec<String>,
    seq: i64,
}

impl ExtState for DummyState {
    fn restore_from(&mut self, seeded: &Self) {
        let kept_seq = self.seq;
        *self = seeded.clone();
        self.seq = kept_seq;
    }
}

struct DummyExt {
    name: &'static str,
    port: u16,
    store: Arc<ExtStore<DummyState>>,
    ready: AtomicBool,
}

impl DummyExt {
    fn new(name: &'static str, port: u16) -> DummyExt {
        DummyExt {
            name,
            port,
            store: Arc::new(ExtStore::new(DummyState::default())),
            ready: AtomicBool::new(true),
        }
    }
}

struct DummyFactory {
    name: &'static str,
    port: u16,
}

impl ExtensionFactory for DummyFactory {
    fn info(&self) -> ExtensionInfo {
        ExtensionInfo {
            name: self.name,
            description: "dummy extension for unit tests",
            default_port: self.port,
            seed_kinds: &["dummy_item"],
            operations: &["dummy/get", "dummy/panic"],
            expose_health_probes: true,
        }
    }

    fn build(&self, _init: ExtInit<'_>) -> Result<Arc<dyn Extension>, ExtError> {
        Ok(Arc::new(DummyExt::new(self.name, self.port)))
    }
}

impl Extension for DummyExt {
    fn info(&self) -> ExtensionInfo {
        ExtensionInfo {
            name: self.name,
            description: "dummy extension for unit tests",
            default_port: self.port,
            seed_kinds: &["dummy_item"],
            operations: &["dummy/get", "dummy/panic"],
            expose_health_probes: true,
        }
    }

    fn readiness(&self) -> Readiness {
        if self.ready.load(Ordering::SeqCst) {
            Readiness::Ready
        } else {
            Readiness::NotReady {
                reason: "draining".to_owned(),
            }
        }
    }

    fn operation_id(&self, method: &Method, path: &str) -> &'static str {
        match (method, path) {
            (&Method::GET, "/items") => "dummy/get",
            (&Method::GET, "/panic") => "dummy/panic",
            _ => "",
        }
    }

    fn load_seed(
        &self,
        entries: Vec<SeedEntry>,
        _ctx: &ExtSeedCtx<'_>,
    ) -> Result<SeedRollback, ExtError> {
        let mut staged = DummyState::default();
        for entry in entries {
            let name = entry
                .body
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ExtError::seed(ApiError::unprocessable(format!(
                        "seed entry {} ({}): name is required",
                        entry.position, entry.kind
                    )))
                })?;
            staged.seq += 1;
            staged.items.push(name.to_owned());
        }
        let (prev_state, prev_snapshot) = self.store.replace_and_snapshot(staged);
        let store = Arc::clone(&self.store);
        Ok(Box::new(move || {
            store.restore_snapshot(prev_state, prev_snapshot);
        }))
    }

    fn apply_admin_kind(
        &self,
        _kind: &str,
        body: Value,
        _ctx: &ExtSeedCtx<'_>,
    ) -> Result<Value, ExtError> {
        let name = body
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| ExtError::admin(ApiError::unprocessable("name is required")))?
            .to_owned();
        let id = self.store.update(|state| {
            state.seq += 1;
            state.items.push(name);
            Ok::<_, ExtError>(state.seq)
        })?;
        Ok(json!({ "id": id }))
    }

    fn prepare_reset(&self) -> Result<ResetCommit, ExtError> {
        let store = Arc::clone(&self.store);
        Ok(Box::new(move || store.reset()))
    }

    fn handle(&self, req: ExtRequest) -> ExtFuture<ExtReply> {
        assert!(req.path != "/sync-panic", "sync boom");
        let items = self
            .store
            .view(|s| Ok::<_, ExtError>(s.items.clone()))
            .unwrap_or_default();
        Box::pin(async move {
            assert!(req.path != "/panic", "boom");
            if req.path == "/items" {
                return ExtReply::json(StatusCode::OK, &json!({ "items": items }))
                    .with_actor("client-1");
            }
            ExtReply::json(StatusCode::NOT_FOUND, &json!({ "error": "not_found" }))
        })
    }

    fn handle_admin(&self, req: ExtAdminRequest) -> ExtFuture<ExtAdminResponse> {
        let items = self
            .store
            .view(|s| Ok::<_, ExtError>(s.items.clone()))
            .unwrap_or_default();
        Box::pin(async move {
            if req.method == Method::GET && req.subpath == ["items"] {
                return admin_json_response(StatusCode::OK, &json!({ "items": items }));
            }
            admin_error_response(&ApiError::not_found())
        })
    }
}

fn resolve_with(
    factories: &[Arc<dyn ExtensionFactory>],
    github_addr: &str,
    vars: &[(&str, &str)],
) -> Result<Vec<ResolvedExtension>, ExtError> {
    let map: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    resolve_extensions(
        factories,
        github_addr.parse::<SocketAddr>().unwrap(),
        1024 * 1024,
        &|name| map.get(name).cloned(),
    )
}

#[test]
fn resolve_extensions_defaults_to_none_and_supports_explicit_or_implicit_addr() {
    // Given two compiled extensions
    let factories: Vec<Arc<dyn ExtensionFactory>> = vec![
        Arc::new(DummyFactory {
            name: "alpha",
            port: 8001,
        }),
        Arc::new(DummyFactory {
            name: "beta",
            port: 8002,
        }),
    ];

    // When no env vars are set
    let empty = resolve_with(&factories, "0.0.0.0:8000", &[]).unwrap();
    // Then zero extensions are enabled
    assert!(empty.is_empty());

    // When HUBDOUBLE_EXT_ALPHA_ADDR is set implicitly
    let implicit = resolve_with(
        &factories,
        "0.0.0.0:8000",
        &[("HUBDOUBLE_EXT_ALPHA_ADDR", ":18001")],
    )
    .unwrap();
    assert_eq!(implicit.len(), 1);
    assert_eq!(implicit[0].config.name, "alpha");
    assert_eq!(implicit[0].config.addr, "0.0.0.0:18001".parse().unwrap());
    assert_eq!(implicit[0].config.base_url, "http://localhost:18001");

    // When HUBDOUBLE_EXTENSIONS lists alpha explicitly without an addr override
    let explicit = resolve_with(
        &factories,
        "0.0.0.0:8000",
        &[
            ("HUBDOUBLE_EXTENSIONS", "alpha"),
            ("HUBDOUBLE_EXT_BETA_ADDR", ":8002"),
        ],
    )
    .unwrap();
    assert_eq!(explicit.len(), 1);
    assert_eq!(explicit[0].config.addr, "0.0.0.0:8001".parse().unwrap());

    // When HUBDOUBLE_EXTENSIONS=none overrides even set addresses
    let none = resolve_with(
        &factories,
        "0.0.0.0:8000",
        &[
            ("HUBDOUBLE_EXTENSIONS", "none"),
            ("HUBDOUBLE_EXT_ALPHA_ADDR", ":8001"),
        ],
    )
    .unwrap();
    assert!(none.is_empty());
}

#[test]
fn resolve_extensions_rejects_unknown_duplicate_and_colliding_ports() {
    let factories: Vec<Arc<dyn ExtensionFactory>> = vec![
        Arc::new(DummyFactory {
            name: "alpha",
            port: 8001,
        }),
        Arc::new(DummyFactory {
            name: "beta",
            port: 8002,
        }),
    ];

    assert!(matches!(
        resolve_with(&factories, "0.0.0.0:8000", &[("HUBDOUBLE_EXTENSIONS", "nope")]),
        Err(ExtError::UnknownExtension(name)) if name == "nope"
    ));
    assert!(matches!(
        resolve_with(
            &factories,
            "0.0.0.0:8000",
            &[("HUBDOUBLE_EXTENSIONS", "alpha,alpha")]
        ),
        Err(ExtError::DuplicateExtension(name)) if name == "alpha"
    ));
    assert!(matches!(
        resolve_with(
            &factories,
            "0.0.0.0:8000",
            &[("HUBDOUBLE_EXT_ALPHA_ADDR", "127.0.0.1:8000")]
        ),
        Err(ExtError::DuplicateAddr { first, second, .. }) if first == "github" && second == "alpha"
    ));
    assert!(matches!(
        resolve_with(
            &factories,
            "0.0.0.0:8000",
            &[
                ("HUBDOUBLE_EXT_ALPHA_ADDR", ":9001"),
                ("HUBDOUBLE_EXT_BETA_ADDR", ":9001"),
            ]
        ),
        Err(ExtError::DuplicateAddr { first, second, .. }) if first == "alpha" && second == "beta"
    ));

    // When multiple listeners use port 0 they are allowed for parallel tests
    let ephemeral = resolve_with(
        &factories,
        "127.0.0.1:0",
        &[
            ("HUBDOUBLE_EXT_ALPHA_ADDR", "127.0.0.1:0"),
            ("HUBDOUBLE_EXT_BETA_ADDR", "127.0.0.1:0"),
        ],
    )
    .unwrap();
    assert_eq!(ephemeral.len(), 2);
}

#[test]
fn ext_store_rolls_back_on_error_and_panic_and_preserves_sequences_on_reset() {
    // Given a seeded store
    let store = ExtStore::new(DummyState::default());
    let _ = store.replace_and_snapshot(DummyState {
        items: vec!["seed".to_owned()],
        seq: 1,
    });

    // When an update returns Err
    let err: Result<(), &'static str> = store.update(|s| {
        s.items.push("bad".to_owned());
        s.seq = 99;
        Err("boom")
    });
    assert!(err.is_err());

    // Then state is unchanged
    let state = store.view(|s| Ok::<_, ()>(s.clone())).unwrap();
    assert_eq!(state.items, ["seed"]);
    assert_eq!(state.seq, 1);

    // When an update panics
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = store.update(|s| -> Result<(), ()> {
            s.items.push("panicked".to_owned());
            panic!("abort tx");
        });
    }));
    assert!(panicked.is_err());
    assert_eq!(
        store.view(|s| Ok::<_, ()>(s.items.clone())).unwrap(),
        ["seed"]
    );

    // When a valid write commits and then reset runs
    store
        .update(|s| {
            s.seq += 1;
            s.items.push("live".to_owned());
            Ok::<_, ()>(())
        })
        .unwrap();
    store.reset();

    // Then seeded rows come back while the sequence keeps counting up
    let after = store.view(|s| Ok::<_, ()>(s.clone())).unwrap();
    assert_eq!(after.items, ["seed"]);
    assert_eq!(after.seq, 2);
}

#[test]
fn fault_table_matches_query_glob_operation_and_body_fill() {
    let table = FaultTable::new();
    let mut q_match = BTreeMap::new();
    q_match.insert("page".to_owned(), "1".to_owned());
    let id = table
        .add(FaultSpec {
            method: Some("get".to_owned()),
            path: Some("/api/public/v1/*".to_owned()),
            operation: Some("aikido/issue_groups/open".to_owned()),
            query: q_match,
            status: Some(429),
            body: None,
            body_fill_bytes: Some(64),
            headers: BTreeMap::from([("retry-after".to_owned(), "12".to_owned())]),
            delay_ms: 0,
            truncate_bytes: None,
            abort_after_bytes: None,
            count: Some(1),
        })
        .unwrap();
    assert_eq!(id, 1);

    let q0 = Query::parse("page=0");
    let q1 = Query::parse("page=1&per_page=100");
    assert!(
        table
            .take(&FaultQuery {
                method: "GET",
                path: "/api/public/v1/open-issue-groups",
                operation: "aikido/issue_groups/open",
                query: &q0,
            })
            .is_none()
    );
    let hit = table
        .take(&FaultQuery {
            method: "GET",
            path: "/api/public/v1/open-issue-groups",
            operation: "aikido/issue_groups/open",
            query: &q1,
        })
        .unwrap();
    assert_eq!(hit.status, Some(429));
    let body = hit.body.unwrap();
    assert_eq!(body.len(), 64);
    assert!(serde_json::from_slice::<Value>(&body).is_ok());
    assert!(table.list().is_empty());
}

#[tokio::test(start_paused = true)]
async fn pipeline_applies_paused_delay_truncation_abort_and_panic_recovery() {
    // Given a mounted dummy extension
    let clock = Arc::new(ManualClock::new(Timestamp::SEED));
    let ext = Arc::new(DummyExt::new("dummy", 8099));
    let mounted = MountedExtension::new(
        ext.clone(),
        ExtConfig {
            name: "dummy",
            addr: "127.0.0.1:0".parse().unwrap(),
            base_url: "http://127.0.0.1:8099".to_owned(),
            seed: None,
            max_body_bytes: 1024,
        },
        clock,
        Arc::new(EmptyGitHubCatalog::default()),
        None,
    );
    mounted
        .load_seed(
            vec![SeedEntry {
                position: 1,
                kind: "dummy_item",
                body: json!({ "name": "hello-world-item" }),
            }],
            &|_| None,
        )
        .unwrap();

    let req = |path: &str| ExtRequest {
        method: Method::GET,
        path: path.to_owned(),
        raw_query: None,
        query: Query::default(),
        headers: HeaderMap::new(),
        body: Bytes::new(),
        peer: IpAddr::V4(Ipv4Addr::LOCALHOST),
    };

    // When a delay + truncate_bytes fault is added
    mounted
        .faults()
        .add(FaultSpec {
            method: Some("GET".to_owned()),
            path: Some("/items".to_owned()),
            operation: None,
            query: BTreeMap::new(),
            status: None,
            body: None,
            body_fill_bytes: None,
            headers: BTreeMap::new(),
            delay_ms: 500,
            truncate_bytes: Some(8),
            abort_after_bytes: None,
            count: Some(1),
        })
        .unwrap();
    let start = tokio::time::Instant::now();
    let truncated = mounted.handle_request(req("/items")).await;
    // Then tokio paused time advanced by 500ms and the real JSON was sliced to 8 bytes
    assert_eq!(start.elapsed(), Duration::from_millis(500));
    assert_eq!(truncated.status(), StatusCode::OK);
    let bytes = truncated.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(bytes.len(), 8);

    // When an abort_after_bytes fault is added
    mounted
        .faults()
        .add(FaultSpec {
            method: None,
            path: Some("/items".to_owned()),
            operation: None,
            query: BTreeMap::new(),
            status: None,
            body: None,
            body_fill_bytes: None,
            headers: BTreeMap::new(),
            delay_ms: 0,
            truncate_bytes: None,
            abort_after_bytes: Some(5),
            count: Some(1),
        })
        .unwrap();
    let aborted = mounted.handle_request(req("/items")).await;
    // Then collecting the body fails with StreamAborted
    assert!(matches!(
        aborted.into_body().collect().await,
        Err(ExtError::StreamAborted)
    ));

    // When the handler panics synchronously or asynchronously
    let sync_recovered = mounted.handle_request(req("/sync-panic")).await;
    assert_eq!(sync_recovered.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let recovered = mounted.handle_request(req("/panic")).await;
    assert_eq!(recovered.status(), StatusCode::INTERNAL_SERVER_ERROR);

    // When readiness flips to NotReady
    ext.ready.store(false, Ordering::SeqCst);
    let readyz = mounted.handle_request(req("/readyz")).await;
    assert_eq!(readyz.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test(start_paused = true)]
async fn ext_log_wait_returns_on_match_and_errors_on_reset() {
    let log = Arc::new(ExtLog::with_capacity(4));
    let waiter = {
        let log = log.clone();
        tokio::spawn(async move { log.wait(Some(0), &["/items".to_owned()]).await })
    };
    tokio::task::yield_now().await;
    log.record(
        Timestamp::SEED,
        "GET",
        "/items",
        Some("page=0"),
        "dummy/get",
        Some("c1"),
        200,
        None,
    );
    let matched = waiter.await.unwrap().unwrap();
    assert_eq!(matched.cursor, 1);

    let reset_waiter = {
        let log = log.clone();
        tokio::spawn(async move { log.wait(Some(1), &["never".to_owned()]).await })
    };
    tokio::task::yield_now().await;
    log.reset();
    assert_eq!(reset_waiter.await.unwrap(), Err(LogGone));
}

#[test]
fn env_expansion_and_html_escape_work() {
    let mut val = json!({"secret": "pre-{{env \"TOKEN\"}}-post"});
    expand_env(&mut val, &|name| {
        (name == "TOKEN").then(|| "xyz".to_owned())
    })
    .unwrap();
    assert_eq!(val["secret"], "pre-xyz-post");
    assert_eq!(
        html_escape("<a href=\"x\">'&'</a>"),
        "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;"
    );
}

#[test]
fn body_fill_bytes_produces_valid_json_for_small_and_large_sizes() {
    // Given faults requesting every positive size from 1 through 20 bytes
    for size in 1..=20 {
        let faults = FaultTable::new();
        faults
            .add(FaultSpec {
                method: None,
                path: Some("/x".to_owned()),
                operation: None,
                query: BTreeMap::new(),
                status: Some(200),
                body: None,
                body_fill_bytes: Some(size),
                headers: BTreeMap::new(),
                delay_ms: 0,
                truncate_bytes: None,
                abort_after_bytes: None,
                count: Some(1),
            })
            .unwrap();
        let matched = faults
            .take(&FaultQuery {
                method: "GET",
                path: "/x",
                operation: "",
                query: &Query::default(),
            })
            .unwrap();
        let body = matched.body.unwrap();
        // Then the payload has the exact requested length and parses as valid JSON
        assert_eq!(body.len(), size);
        assert!(
            serde_json::from_slice::<Value>(&body).is_ok(),
            "size={size} body={body:?}"
        );
    }
}

#[test]
fn ext_store_restore_snapshot_restores_both_live_state_and_reset_snapshot() {
    // Given a store with an initial committed seed
    let store = ExtStore::new(DummyState::default());
    let _ = store.replace_and_snapshot(DummyState {
        items: vec!["v1".to_owned()],
        seq: 1,
    });

    // When a second seed stages and then rolls back with the captured backup
    let (prev_state, prev_snapshot) = store.replace_and_snapshot(DummyState {
        items: vec!["v2".to_owned()],
        seq: 2,
    });
    store.restore_snapshot(prev_state, prev_snapshot);

    // Then both live state and subsequent resets reflect v1
    assert_eq!(
        store.view(|s| Ok::<_, ExtError>(s.items.clone())).unwrap(),
        vec!["v1"]
    );
    store.reset();
    assert_eq!(
        store.view(|s| Ok::<_, ExtError>(s.items.clone())).unwrap(),
        vec!["v1"]
    );
}

#[test]
fn fault_table_rejects_1xx_status_zero_count_and_invalid_headers() {
    let faults = FaultTable::new();
    let base = FaultSpec {
        method: None,
        path: None,
        operation: None,
        query: BTreeMap::new(),
        status: Some(503),
        body: None,
        body_fill_bytes: None,
        headers: BTreeMap::new(),
        delay_ms: 0,
        truncate_bytes: None,
        abort_after_bytes: None,
        count: None,
    };

    // Given 1xx status, count=0, and invalid header name/value
    let bad_status = FaultSpec {
        status: Some(103),
        ..base.clone()
    };
    let bad_count = FaultSpec {
        count: Some(0),
        ..base.clone()
    };
    let bad_header_name = FaultSpec {
        headers: BTreeMap::from([("bad header".to_owned(), "v".to_owned())]),
        ..base.clone()
    };
    let bad_header_value = FaultSpec {
        headers: BTreeMap::from([("x-test".to_owned(), "bad\r\nvalue".to_owned())]),
        ..base
    };

    // Then each is rejected with 422 and leaves the fault table empty
    assert_eq!(faults.add(bad_status).unwrap_err().status, 422);
    assert_eq!(faults.add(bad_count).unwrap_err().status, 422);
    assert_eq!(faults.add(bad_header_name).unwrap_err().status, 422);
    assert_eq!(faults.add(bad_header_value).unwrap_err().status, 422);
    assert!(faults.list().is_empty());
}

#[test]
fn config_rejects_base_url_with_path_or_query_and_detects_v4_v6_wildcard_clash() {
    let factory: Arc<dyn ExtensionFactory> = Arc::new(DummyFactory {
        name: "alpha",
        port: 8001,
    });
    let beta: Arc<dyn ExtensionFactory> = Arc::new(DummyFactory {
        name: "beta",
        port: 8002,
    });

    // Given BASE_URL with a path or query
    assert!(matches!(
        resolve_with(
            &[Arc::clone(&factory)],
            "0.0.0.0:8000",
            &[
                ("HUBDOUBLE_EXT_ALPHA_ADDR", ":8001"),
                (
                    "HUBDOUBLE_EXT_ALPHA_BASE_URL",
                    "http://localhost:8001/prefix"
                ),
            ]
        ),
        Err(ExtError::Config { .. })
    ));
    assert!(matches!(
        resolve_with(
            &[Arc::clone(&factory)],
            "0.0.0.0:8000",
            &[
                ("HUBDOUBLE_EXT_ALPHA_ADDR", ":8001"),
                ("HUBDOUBLE_EXT_ALPHA_BASE_URL", "http://localhost:8001?a=1"),
            ]
        ),
        Err(ExtError::Config { .. })
    ));

    // Given 0.0.0.0:8001 and [::]:8001 across two extensions
    assert!(matches!(
        resolve_with(
            &[Arc::clone(&factory), Arc::clone(&beta)],
            "0.0.0.0:8000",
            &[
                ("HUBDOUBLE_EXT_ALPHA_ADDR", "0.0.0.0:8001"),
                ("HUBDOUBLE_EXT_BETA_ADDR", "[::]:8001"),
            ]
        ),
        Err(ExtError::DuplicateAddr { .. })
    ));

    // Given 127.0.0.1:8001 and dual-stack [::]:8001
    assert!(matches!(
        resolve_with(
            &[Arc::clone(&factory), Arc::clone(&beta)],
            "0.0.0.0:8000",
            &[
                ("HUBDOUBLE_EXT_ALPHA_ADDR", "127.0.0.1:8001"),
                ("HUBDOUBLE_EXT_BETA_ADDR", "[::]:8001"),
            ]
        ),
        Err(ExtError::DuplicateAddr { .. })
    ));

    // Given 0.0.0.0:8000 and [::1]:8000 across IPv4 wildcard and IPv6 loopback
    let ok = resolve_with(
        &[factory],
        "0.0.0.0:8000",
        &[("HUBDOUBLE_EXT_ALPHA_ADDR", "[::1]:8000")],
    )
    .unwrap();
    assert_eq!(ok.len(), 1);
}

#[tokio::test]
async fn ext_body_stream_truncates_and_aborts_lazily_without_pulling_extra_chunks() {
    use std::sync::atomic::AtomicUsize;

    // Given a lazy stream that counts how many chunks were pulled
    let pulled = Arc::new(AtomicUsize::new(0));
    let pulled_trunc = Arc::clone(&pulled);
    let stream = ExtBody::stream(Box::new(move || {
        let n = pulled_trunc.fetch_add(1, Ordering::SeqCst);
        (n < 10).then(|| Bytes::from_static(b"0123456789"))
    }))
    .truncate(15);

    // When collecting the truncated stream
    let bytes = stream.collect().await.unwrap().to_bytes();

    // Then only the two chunks needed for 15 bytes were produced
    assert_eq!(bytes, Bytes::from_static(b"012345678901234"));
    assert_eq!(pulled.load(Ordering::SeqCst), 2);

    // When aborting a lazy stream after 12 bytes
    let pulled_abort = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&pulled_abort);
    let mut aborted = ExtBody::stream(Box::new(move || {
        let n = counter.fetch_add(1, Ordering::SeqCst);
        (n < 10).then(|| Bytes::from_static(b"abcdefghij"))
    }))
    .abort_stream_after(12);
    let mut received = Vec::new();
    let mut saw_abort = false;
    while let Some(frame) = aborted.frame().await {
        match frame {
            Ok(f) => {
                if let Ok(data) = f.into_data() {
                    received.extend_from_slice(&data);
                }
            }
            Err(ExtError::StreamAborted) => {
                saw_abort = true;
                break;
            }
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert!(saw_abort);
    assert_eq!(received, b"abcdefghijab");
    assert_eq!(pulled_abort.load(Ordering::SeqCst), 2);
}

#[test]
fn query_parse_strict_rejects_invalid_utf8_percent_escapes() {
    // Given valid and invalid UTF-8 query strings
    let ok = Query::parse_strict("revoke_tokens=true&name=a+b").unwrap();
    assert_eq!(ok.get("revoke_tokens"), Some("true"));
    assert_eq!(ok.get("name"), Some("a b"));

    // Then invalid UTF-8 percent-escapes fail strict parsing
    assert!(Query::parse_strict("revoke_tokens=%FF").is_err());
    assert!(Query::parse_strict("revoke_tokens=%FF&revoke_tokens=true").is_err());
}
