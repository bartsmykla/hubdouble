use std::collections::BTreeMap;
use std::hint::black_box;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use bytes::Bytes;
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use http::{HeaderMap, Method, StatusCode};
use hubdouble_ext::{
    EmptyGitHubCatalog, ExtAdminRequest, ExtAdminResponse, ExtConfig, ExtError, ExtFuture, ExtLog,
    ExtReply, ExtRequest, ExtSeedCtx, ExtState, ExtStore, Extension, ExtensionInfo, FaultQuery,
    FaultSpec, FaultTable, MountedExtension, Query, ResetCommit, SeedEntry, SeedRollback,
    admin_error_response,
};
use hubdouble_model::{ApiError, ManualClock, Timestamp};
use serde_json::Value;

#[derive(Clone, Default)]
struct BenchState {
    entries: BTreeMap<i64, Arc<String>>,
    counter: i64,
}

impl ExtState for BenchState {
    fn restore_from(&mut self, seeded: &Self) {
        *self = seeded.clone();
    }
}

struct NoopExt;

impl Extension for NoopExt {
    fn info(&self) -> ExtensionInfo {
        ExtensionInfo {
            name: "noop",
            description: "benchmark no-op extension",
            default_port: 8099,
            seed_kinds: &[],
            operations: &["noop/ping"],
            expose_health_probes: true,
        }
    }

    fn operation_id(&self, _method: &Method, _path: &str) -> &'static str {
        "noop/ping"
    }

    fn load_seed(
        &self,
        _entries: Vec<SeedEntry>,
        _ctx: &ExtSeedCtx<'_>,
    ) -> Result<SeedRollback, ExtError> {
        Ok(Box::new(|| {}))
    }

    fn apply_admin_kind(
        &self,
        _kind: &str,
        _body: Value,
        _ctx: &ExtSeedCtx<'_>,
    ) -> Result<Value, ExtError> {
        Err(ExtError::admin(ApiError::not_found()))
    }

    fn prepare_reset(&self) -> Result<ResetCommit, ExtError> {
        Ok(Box::new(|| {}))
    }

    fn handle(&self, _req: ExtRequest) -> ExtFuture<ExtReply> {
        Box::pin(std::future::ready(ExtReply::raw(
            StatusCode::OK,
            "application/json; charset=utf-8",
            Bytes::from_static(b"{}"),
        )))
    }

    fn handle_admin(&self, _req: ExtAdminRequest) -> ExtFuture<ExtAdminResponse> {
        Box::pin(std::future::ready(admin_error_response(
            &ApiError::not_found(),
        )))
    }
}

fn ext_hot_paths(c: &mut Criterion) {
    let empty_faults = FaultTable::new();
    let parsed_query = Query::parse("filter_code_repo_id=42&page=0&per_page=100");
    let fq = FaultQuery {
        method: "GET",
        path: "/api/public/v1/open-issue-groups",
        operation: "aikido/issue_groups/open",
        query: &parsed_query,
    };
    c.bench_function("ext fault lookup without faults", |b| {
        b.iter(|| black_box(empty_faults.take(black_box(&fq))));
    });

    let active_faults = FaultTable::new();
    active_faults
        .add(FaultSpec {
            method: Some("GET".to_owned()),
            path: Some("/api/public/v1/issues/*".to_owned()),
            operation: None,
            query: BTreeMap::from([("page".to_owned(), "9".to_owned())]),
            status: Some(503),
            body: None,
            body_fill_bytes: None,
            headers: BTreeMap::new(),
            delay_ms: 0,
            truncate_bytes: None,
            abort_after_bytes: None,
            count: None,
        })
        .unwrap_or_else(|e| panic!("add fault: {e}"));
    c.bench_function("ext fault lookup with non-matching glob rule", |b| {
        b.iter(|| black_box(active_faults.take(black_box(&fq))));
    });

    let log = ExtLog::default();
    c.bench_function("ext log record", |b| {
        b.iter(|| {
            log.record(
                Timestamp::SEED,
                black_box("GET"),
                black_box("/api/public/v1/open-issue-groups"),
                black_box(Some("filter_code_repo_id=42&page=0&per_page=100")),
                black_box("aikido/issue_groups/open"),
                black_box(Some("bench-client")),
                200,
                None,
            );
        });
    });

    c.bench_function("ext query parse", |b| {
        b.iter(|| {
            black_box(Query::parse(black_box(
                "filter_code_repo_id=42&page=0&per_page=100&filter_name=local-e2e",
            )))
        });
    });

    let mut initial = BenchState::default();
    for id in 0..256 {
        initial.entries.insert(id, Arc::new(format!("item-{id}")));
    }
    let store = ExtStore::new(initial);
    c.bench_function("ext store view", |b| {
        b.iter(|| {
            store
                .view(|s| Ok::<_, ()>(black_box(s.entries.contains_key(&128))))
                .unwrap_or_else(|()| panic!("view failed"))
        });
    });
    c.bench_function("ext store update_in_place", |b| {
        b.iter(|| {
            store.update_in_place(|s| {
                s.counter = s.counter.wrapping_add(1);
                black_box(s.counter)
            })
        });
    });
    c.bench_function("ext store update with rollback clone", |b| {
        b.iter(|| {
            store
                .update(|s| {
                    s.counter = s.counter.wrapping_add(1);
                    Ok::<_, ()>(black_box(s.counter))
                })
                .unwrap_or_else(|()| panic!("update failed"))
        });
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| panic!("runtime: {e}"));
    let mounted = MountedExtension::new(
        Arc::new(NoopExt),
        ExtConfig {
            name: "noop",
            addr: "127.0.0.1:0"
                .parse()
                .unwrap_or_else(|e| panic!("addr: {e}")),
            base_url: "http://localhost:8099".to_owned(),
            seed: None,
            max_body_bytes: 1024 * 1024,
        },
        Arc::new(ManualClock::new(Timestamp::SEED)),
        Arc::new(EmptyGitHubCatalog::default()),
        Some(Arc::new(|record| {
            let _ = black_box(record.status);
        })),
    );
    c.bench_function("ext pipeline handle_request", |b| {
        b.iter_batched(
            || ExtRequest {
                method: Method::GET,
                path: "/ping".to_owned(),
                raw_query: None,
                query: Query::default(),
                headers: HeaderMap::new(),
                body: Bytes::new(),
                peer: IpAddr::V4(Ipv4Addr::LOCALHOST),
            },
            |req| black_box(rt.block_on(mounted.handle_request(black_box(req)))),
            BatchSize::SmallInput,
        );
    });
}

criterion_group!(benches, ext_hot_paths);
criterion_main!(benches);
