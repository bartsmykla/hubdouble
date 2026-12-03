use std::hint::black_box;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use http::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use http::{HeaderMap, Method};
use http_body_util::BodyExt as _;
use hubdouble_ext::{
    EmptyGitHubCatalog, ExtConfig, ExtInit, ExtLogSink, ExtRequest, MountedExtension, Query,
    SeedEntry,
};
use hubdouble_model::{ManualClock, Timestamp};
use serde_json::json;

fn build_fixture(repo_count: i64, groups_per_repo: i64, issues_count: i64) -> MountedExtension {
    let clock = Arc::new(ManualClock::new(Timestamp::SEED));
    let github = Arc::new(EmptyGitHubCatalog::default());
    let config = ExtConfig {
        name: hubdouble_ext_aikido::NAME,
        addr: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        base_url: "http://127.0.0.1:8001".to_owned(),
        seed: None,
        max_body_bytes: 16 * 1024 * 1024,
    };
    let ext = hubdouble_ext_aikido::factory()
        .build(ExtInit {
            config: config.clone(),
            clock: clock.clone(),
            env: &|_| None,
            github: github.clone(),
        })
        .unwrap_or_else(|e| panic!("build aikido: {e}"));
    let sink: ExtLogSink = Arc::new(|record| {
        let _ = black_box(record.status);
    });
    let mounted = MountedExtension::new(ext, config, clock, github, Some(sink));
    let mut seed = Vec::new();
    seed.push(SeedEntry {
        position: 1,
        kind: "aikido_oauth_client",
        body: json!({
            "client_id": "bench-client",
            "client_secret": "bench-secret",
            "tokens": [{ "token": "bench-bearer" }]
        }),
    });
    for id in 1..=repo_count {
        seed.push(SeedEntry {
            position: seed.len() + 1,
            kind: "aikido_code_repo",
            body: json!({
                "id": id,
                "name": format!("service-repo-{id}"),
                "project": "octo-org",
                "url": format!("https://github.com/octo-org/service-repo-{id}"),
                "branch": "main"
            }),
        });
    }
    let mut next_group = 1;
    for repo_id in 1..=repo_count.min(10) {
        for _ in 0..groups_per_repo {
            seed.push(SeedEntry {
                position: seed.len() + 1,
                kind: "aikido_issue_group",
                body: json!({
                    "id": next_group,
                    "code_repo_id": repo_id,
                    "title": format!("pkg-{next_group}"),
                    "type": "open_source",
                    "severity": "high",
                    "severity_score": 82.0,
                    "related_cve_ids": ["CVE-2025-22872"]
                }),
            });
            next_group += 1;
        }
    }
    for issue_id in 1..=issues_count {
        seed.push(SeedEntry {
            position: seed.len() + 1,
            kind: "aikido_issue",
            body: json!({
                "id": issue_id,
                "group_id": 1,
                "code_repo_id": 1,
                "affected_file": "go.mod",
                "affected_package": "golang.org/x/net",
                "start_line": 12,
                "cve_id": "CVE-2025-22872",
                "installed_version": "0.35.0",
                "patched_versions": ["0.38.0"],
                "exploitability": "known_exploit"
            }),
        });
    }
    mounted
        .load_seed(seed, &|_| None)
        .unwrap_or_else(|e| panic!("load seed: {e}"));
    mounted
}

fn aikido_oauth_benchmark(c: &mut Criterion) {
    const TOKEN_BATCH: u64 = 64;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| panic!("runtime: {e}"));
    let mounted = build_fixture(1_000, 150, 10_000);
    let mut auth_headers = HeaderMap::new();
    let basic = STANDARD.encode("bench-client:bench-secret");
    auth_headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Basic {basic}")).unwrap_or_else(|e| panic!("header: {e}")),
    );
    auth_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    c.bench_function("aikido_oauth_token", |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            let mut remaining = iters;
            while remaining > 0 {
                let batch = remaining.min(TOKEN_BATCH);
                let mut reqs = Vec::with_capacity(usize::try_from(batch).unwrap_or(64));
                for _ in 0..batch {
                    reqs.push(ExtRequest {
                        method: Method::POST,
                        path: "/api/oauth/token".to_owned(),
                        raw_query: None,
                        query: Query::default(),
                        headers: auth_headers.clone(),
                        body: Bytes::from_static(br#"{"grant_type":"client_credentials"}"#),
                        peer: IpAddr::V4(Ipv4Addr::LOCALHOST),
                    });
                }
                let start = Instant::now();
                for req in reqs {
                    black_box(rt.block_on(mounted.handle_request(black_box(req))));
                }
                total += start.elapsed();
                let _ = rt.block_on(mounted.handle_admin(
                    Method::POST,
                    &["tokens".to_owned(), "revoke".to_owned()],
                    Query::default(),
                    HeaderMap::new(),
                    Bytes::from_static(b"{}"),
                ));
                remaining -= batch;
            }
            total
        });
    });
}

fn aikido_read_benchmarks(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| panic!("runtime: {e}"));
    let read_mounted = build_fixture(1_000, 150, 10_000);
    let mut bearer = HeaderMap::new();
    bearer.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer bench-bearer"),
    );

    c.bench_function("aikido_list_repos_1000_filtered", |b| {
        let query = Query::parse("filter_name=repo-500&page=0&per_page=200");
        b.iter_batched(
            || ExtRequest {
                method: Method::GET,
                path: "/api/public/v1/repositories/code".to_owned(),
                raw_query: Some("filter_name=repo-500&page=0&per_page=200".to_owned()),
                query: query.clone(),
                headers: bearer.clone(),
                body: Bytes::new(),
                peer: IpAddr::V4(Ipv4Addr::LOCALHOST),
            },
            |req| black_box(rt.block_on(read_mounted.handle_request(black_box(req)))),
            BatchSize::SmallInput,
        );
    });

    c.bench_function("aikido_open_issue_groups_page", |b| {
        let query = Query::parse("filter_code_repo_id=1&page=0&per_page=100");
        b.iter_batched(
            || ExtRequest {
                method: Method::GET,
                path: "/api/public/v1/open-issue-groups".to_owned(),
                raw_query: Some("filter_code_repo_id=1&page=0&per_page=100".to_owned()),
                query: query.clone(),
                headers: bearer.clone(),
                body: Bytes::new(),
                peer: IpAddr::V4(Ipv4Addr::LOCALHOST),
            },
            |req| black_box(rt.block_on(read_mounted.handle_request(black_box(req)))),
            BatchSize::SmallInput,
        );
    });

    c.bench_function("aikido_export_10000_issues", |b| {
        let query = Query::parse("format=json&filter_status=open&filter_code_repo_id=1");
        b.iter_batched(
            || ExtRequest {
                method: Method::GET,
                path: "/api/public/v1/issues/export".to_owned(),
                raw_query: Some("format=json&filter_status=open&filter_code_repo_id=1".to_owned()),
                query: query.clone(),
                headers: bearer.clone(),
                body: Bytes::new(),
                peer: IpAddr::V4(Ipv4Addr::LOCALHOST),
            },
            |req| {
                let bytes = rt.block_on(async {
                    let resp = read_mounted.handle_request(black_box(req)).await;
                    resp.into_body()
                        .collect()
                        .await
                        .unwrap_or_else(|e| panic!("collect export: {e}"))
                        .to_bytes()
                });
                black_box(bytes)
            },
            BatchSize::SmallInput,
        );
    });

    c.bench_function("aikido_queue_deep_link", |b| {
        let query = Query::parse("sidebarIssue=1");
        b.iter_batched(
            || ExtRequest {
                method: Method::GET,
                path: "/queue".to_owned(),
                raw_query: Some("sidebarIssue=1".to_owned()),
                query: query.clone(),
                headers: HeaderMap::new(),
                body: Bytes::new(),
                peer: IpAddr::V4(Ipv4Addr::LOCALHOST),
            },
            |req| black_box(rt.block_on(read_mounted.handle_request(black_box(req)))),
            BatchSize::SmallInput,
        );
    });
}

criterion_group!(benches, aikido_oauth_benchmark, aikido_read_benchmarks);
criterion_main!(benches);
