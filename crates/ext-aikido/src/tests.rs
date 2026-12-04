use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt as _;
use hubdouble_ext::{
    ExtConfig, ExtInit, ExtRequest, GitHubCatalog, GitHubRepoRef, MountedExtension, Query,
    SeedEntry,
};
use hubdouble_model::{ManualClock, Timestamp};
use serde_json::{Value, json};

use crate::factory;

struct StubGitHub {
    repos: Vec<GitHubRepoRef>,
    base_url: String,
    web_url: String,
}

impl GitHubCatalog for StubGitHub {
    fn repo_by_full_name(&self, owner: &str, name: &str) -> Option<GitHubRepoRef> {
        self.repos
            .iter()
            .find(|r| r.owner.eq_ignore_ascii_case(owner) && r.name.eq_ignore_ascii_case(name))
            .cloned()
    }

    fn repo_by_id(&self, id: i64) -> Option<GitHubRepoRef> {
        self.repos.iter().find(|r| r.id == id).cloned()
    }

    fn repos(&self) -> Vec<GitHubRepoRef> {
        self.repos.clone()
    }

    fn github_base_url(&self) -> &str {
        &self.base_url
    }

    fn github_web_url(&self) -> &str {
        &self.web_url
    }
}

fn mount(
    seed: Vec<SeedEntry>,
    repos: Vec<GitHubRepoRef>,
    env: &[(&str, &str)],
) -> (MountedExtension, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(Timestamp::SEED));
    let github: Arc<dyn GitHubCatalog> = Arc::new(StubGitHub {
        repos,
        base_url: "http://hubdouble:8000".to_owned(),
        web_url: "https://github.com".to_owned(),
    });
    let config = ExtConfig {
        name: crate::NAME,
        addr: "127.0.0.1:0".parse().unwrap(),
        base_url: "http://127.0.0.1:8001".to_owned(),
        seed: None,
        max_body_bytes: 1024 * 1024,
    };
    let lookup = |name: &str| {
        env.iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| (*v).to_owned())
    };
    let ext = factory()
        .build(ExtInit {
            config: config.clone(),
            clock: clock.clone(),
            env: &lookup,
            github: Arc::clone(&github),
        })
        .unwrap();
    let mounted = MountedExtension::new(ext, config, clock.clone(), github, None);
    mounted.load_seed(seed, &lookup).unwrap();
    (mounted, clock)
}

async fn send(
    mounted: &MountedExtension,
    method: Method,
    path_and_query: &str,
    headers: HeaderMap,
    body: impl Into<Bytes>,
) -> (StatusCode, HeaderMap, Bytes) {
    let (path, raw_query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
        None => (path_and_query.to_owned(), None),
    };
    let query = Query::parse(raw_query.as_deref().unwrap_or(""));
    let resp = mounted
        .handle_request(ExtRequest {
            method,
            path,
            raw_query,
            query,
            headers,
            body: body.into(),
            peer: IpAddr::V4(Ipv4Addr::LOCALHOST),
        })
        .await;
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, resp_headers, bytes)
}

async fn get_json(
    mounted: &MountedExtension,
    path_and_query: &str,
    token: &str,
) -> (StatusCode, HeaderMap, Value) {
    let (status, headers, bytes) = send(
        mounted,
        Method::GET,
        path_and_query,
        bearer_headers(token),
        "",
    )
    .await;
    (status, headers, serde_json::from_slice(&bytes).unwrap())
}

fn seed_entry(position: usize, kind: &'static str, body: Value) -> SeedEntry {
    SeedEntry {
        position,
        kind,
        body,
    }
}

fn basic_headers(id: &str, secret: &str, content_type: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let encoded = STANDARD.encode(format!("{id}:{secret}"));
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Basic {encoded}")).unwrap(),
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers
}

fn bearer_headers(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    );
    headers
}

#[tokio::test]
async fn oauth_validates_basic_json_form_unsupported_grant_and_clock_expiry() {
    // Given an Aikido extension with one OAuth client (TTL 120s)
    let (mounted, clock) = mount(
        vec![SeedEntry {
            position: 1,
            kind: "aikido_oauth_client",
            body: json!({
                "client_id": "cid-1",
                "client_secret": "sec-1",
                "token_ttl_seconds": 120
            }),
        }],
        Vec::new(),
        &[],
    );

    // When requesting a token with Basic Auth + JSON body
    let (status, _, bytes) = send(
        &mounted,
        Method::POST,
        "/api/oauth/token",
        basic_headers("cid-1", "sec-1", "application/json"),
        r#"{"grant_type":"client_credentials"}"#,
    )
    .await;
    // Then 200 returns access_token, Bearer, and expires_in
    assert_eq!(status, StatusCode::OK);
    let tok_json: Value = serde_json::from_slice(&bytes).unwrap();
    let token = tok_json["access_token"].as_str().unwrap().to_owned();
    assert_eq!(tok_json["token_type"], "Bearer");
    assert_eq!(tok_json["expires_in"], 120);

    // When requesting a token with form-encoded body (without Basic header)
    let mut form_headers = HeaderMap::new();
    form_headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    let (form_status, _, _) = send(
        &mounted,
        Method::POST,
        "/api/oauth/token",
        form_headers,
        "grant_type=client_credentials&client_id=cid-1&client_secret=sec-1",
    )
    .await;
    assert_eq!(form_status, StatusCode::OK);

    // When credentials are wrong -> 401
    let (bad_creds, _, _) = send(
        &mounted,
        Method::POST,
        "/api/oauth/token",
        basic_headers("cid-1", "wrong", "application/json"),
        r#"{"grant_type":"client_credentials"}"#,
    )
    .await;
    assert_eq!(bad_creds, StatusCode::UNAUTHORIZED);

    // When grant_type is unsupported -> 400 (RFC 6749 section 5.2)
    let (bad_grant, _, bad_grant_bytes) = send(
        &mounted,
        Method::POST,
        "/api/oauth/token",
        basic_headers("cid-1", "sec-1", "application/json"),
        r#"{"grant_type":"password"}"#,
    )
    .await;
    assert_eq!(bad_grant, StatusCode::BAD_REQUEST);
    let err_json: Value = serde_json::from_slice(&bad_grant_bytes).unwrap();
    assert_eq!(err_json["error"], "unsupported_grant_type");

    // When calling a protected endpoint before and after clock expiry
    let (before_exp, _, _) = send(
        &mounted,
        Method::GET,
        "/api/public/v1/repositories/code",
        bearer_headers(&token),
        "",
    )
    .await;
    assert_eq!(before_exp, StatusCode::OK);

    clock.advance(120);
    let (after_exp, _, _) = send(
        &mounted,
        Method::GET,
        "/api/public/v1/repositories/code",
        bearer_headers(&token),
        "",
    )
    .await;
    assert_eq!(after_exp, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn code_repos_resolve_github_catalog_support_multibranch_filter_and_pagination() {
    // Given a GitHub repo referenced by two Aikido branch entries plus a third standalone repo
    let gh_repo = GitHubRepoRef {
        id: 10,
        owner: "octo-org".to_owned(),
        name: "local-e2e".to_owned(),
        full_name: "octo-org/local-e2e".to_owned(),
        default_branch: "main".to_owned(),
        private: true,
        web_url: "https://github.com/octo-org/local-e2e".to_owned(),
    };
    let (mounted, _) = mount(
        vec![
            seed_entry(
                1,
                "aikido_oauth_client",
                json!({ "client_id": "c", "client_secret": "s", "tokens": [{ "token": "tok-1" }] }),
            ),
            seed_entry(
                2,
                "aikido_code_repo",
                json!({ "id": 42, "github_repo": "octo-org/local-e2e" }),
            ),
            seed_entry(
                3,
                "aikido_code_repo",
                json!({ "id": 43, "github_repo": "octo-org/local-e2e", "branch": "release/v1" }),
            ),
            seed_entry(
                4,
                "aikido_code_repo",
                json!({
                    "name": "other-svc",
                    "project": "octo-org",
                    "url": "https://github.com/octo-org/other-svc",
                    "branch": "main"
                }),
            ),
        ],
        vec![gh_repo],
        &[],
    );

    // When listing with filter_name
    let (status, _, filtered) = get_json(
        &mounted,
        "/api/public/v1/repositories/code?filter_name=LOCAL-E2E",
        "tok-1",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let arr = filtered.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["id"], 42);
    assert_eq!(arr[0]["branch"], "main");
    assert_eq!(arr[0]["url"], "https://github.com/octo-org/local-e2e");
    assert_eq!(arr[1]["id"], 43);
    assert_eq!(arr[1]["branch"], "release/v1");

    // When paging with per_page=2 across 3 repos (and past the last page)
    let (_, _, p0) = get_json(
        &mounted,
        "/api/public/v1/repositories/code?page=0&per_page=2",
        "tok-1",
    )
    .await;
    assert_eq!(p0.as_array().unwrap().len(), 2);

    let (_, _, p1) = get_json(
        &mounted,
        "/api/public/v1/repositories/code?page=1&per_page=2",
        "tok-1",
    )
    .await;
    assert_eq!(p1.as_array().unwrap().len(), 1);
    assert_eq!(p1[0]["id"], 44);

    let (overflow_status, _, overflow_body) = get_json(
        &mounted,
        "/api/public/v1/repositories/code?page=999999999999999999&per_page=200",
        "tok-1",
    )
    .await;
    assert_eq!(overflow_status, StatusCode::OK);
    assert_eq!(overflow_body, json!([]));
}

#[tokio::test]
async fn open_issue_groups_sets_exact_x_has_next_page_at_page_boundaries() {
    // Given 100 open groups on repo 1, 101 open groups on repo 2, and 1 closed group on repo 1
    let mut seed = vec![
        seed_entry(
            1,
            "aikido_oauth_client",
            json!({ "client_id": "c", "client_secret": "s", "tokens": [{ "token": "tok-1" }] }),
        ),
        seed_entry(
            2,
            "aikido_code_repo",
            json!({ "id": 1, "name": "r1", "project": "org", "url": "https://github.com/org/r1" }),
        ),
        seed_entry(
            3,
            "aikido_code_repo",
            json!({ "id": 2, "name": "r2", "project": "org", "url": "https://github.com/org/r2" }),
        ),
    ];
    for i in 1..=100 {
        seed.push(seed_entry(
            seed.len() + 1,
            "aikido_issue_group",
            json!({
                "code_repo_id": 1,
                "title": format!("g1-{i}"),
                "type": "open_source",
                "severity": "high",
                "group_status": if i % 2 == 0 { "pull_request_open" } else { "open" }
            }),
        ));
    }
    seed.push(seed_entry(
        seed.len() + 1,
        "aikido_issue_group",
        json!({
            "code_repo_id": 1,
            "title": "closed-group",
            "type": "sast",
            "severity": "low",
            "status": "closed"
        }),
    ));
    for i in 1..=101 {
        seed.push(seed_entry(
            seed.len() + 1,
            "aikido_issue_group",
            json!({
                "code_repo_id": 2,
                "title": format!("g2-{i}"),
                "type": "leaked_secret",
                "severity": "critical"
            }),
        ));
    }
    let (mounted, _) = mount(seed, Vec::new(), &[]);

    // When listing repo 1 with exact 100 items and per_page=100 -> X-Has-Next-Page is false
    let (s1, h1, b1) = get_json(
        &mounted,
        "/api/public/v1/open-issue-groups?filter_code_repo_id=1&page=0&per_page=100",
        "tok-1",
    )
    .await;
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(h1.get("x-has-next-page").unwrap(), "false");
    assert_eq!(b1.as_array().unwrap().len(), 100);

    // When listing repo 2 with 101 items and per_page=100 -> page 0 is true, page 1 is false
    let (_, h2_p0, b2_p0) = get_json(
        &mounted,
        "/api/public/v1/open-issue-groups?filter_code_repo_id=2&page=0&per_page=100",
        "tok-1",
    )
    .await;
    assert_eq!(h2_p0.get("x-has-next-page").unwrap(), "true");
    assert_eq!(b2_p0.as_array().unwrap().len(), 100);

    let (_, h2_p1, b2_p1) = get_json(
        &mounted,
        "/api/public/v1/open-issue-groups?filter_code_repo_id=2&page=1&per_page=100",
        "tok-1",
    )
    .await;
    assert_eq!(h2_p1.get("x-has-next-page").unwrap(), "false");
    assert_eq!(b2_p1.as_array().unwrap().len(), 1);
}

fn sample_seed() -> Vec<SeedEntry> {
    vec![
        SeedEntry {
            position: 1,
            kind: "aikido_oauth_client",
            body: json!({
                "client_id": "c",
                "client_secret": "s",
                "tokens": [{ "token": "tok-1" }]
            }),
        },
        SeedEntry {
            position: 2,
            kind: "aikido_code_repo",
            body: json!({
                "id": 42,
                "name": "local-e2e",
                "project": "octo-org",
                "url": "https://github.com/octo-org/local-e2e",
                "branch": "main"
            }),
        },
        SeedEntry {
            position: 3,
            kind: "aikido_issue_group",
            body: json!({
                "id": 777,
                "code_repo_id": 42,
                "title": "golang.org/x/net <script>",
                "type": "open_source",
                "severity": "high",
                "severity_score": 82.0,
                "related_cve_ids": ["CVE-2025-22872"]
            }),
        },
        SeedEntry {
            position: 4,
            kind: "aikido_issue",
            body: json!({
                "id": 9001,
                "group_id": 777,
                "affected_file": "go.mod",
                "affected_package": "golang.org/x/net",
                "start_line": 12,
                "cve_id": "CVE-2025-22872",
                "installed_version": "0.35.0",
                "patched_versions": ["0.38.0"],
                "exploitability": "known_exploit"
            }),
        },
    ]
}

#[tokio::test]
async fn issues_export_and_queue_stub_work() {
    // Given one repo, one issue group, and one issue
    let (mounted, _) = mount(sample_seed(), Vec::new(), &[]);

    // When exporting open issues as JSON
    let (status, _, bytes) = send(
        &mounted,
        Method::GET,
        "/api/public/v1/issues/export?format=json&filter_status=open&filter_code_repo_id=42",
        bearer_headers("tok-1"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let exported: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(exported[0]["id"], 9001);
    assert_eq!(exported[0]["group_id"], 777);
    assert_eq!(exported[0]["code_repo_branch_name"], "main");
    assert_eq!(exported[0]["patched_versions"], json!(["0.38.0"]));

    // When requesting an unsupported export format -> 400
    let (bad_fmt, _, _) = send(
        &mounted,
        Method::GET,
        "/api/public/v1/issues/export?format=csv",
        bearer_headers("tok-1"),
        "",
    )
    .await;
    assert_eq!(bad_fmt, StatusCode::BAD_REQUEST);

    // When hitting /queue?sidebarIssue=9001 and an unknown issue
    let (q_ok, _, q_body) = send(
        &mounted,
        Method::GET,
        "/queue?sidebarIssue=9001",
        HeaderMap::new(),
        "",
    )
    .await;
    assert_eq!(q_ok, StatusCode::OK);
    let html = String::from_utf8(q_body.to_vec()).unwrap();
    assert!(html.contains("&lt;script&gt;"));
    assert!(html.contains("CVE-2025-22872"));

    let (q_missing, _, _) = send(
        &mounted,
        Method::GET,
        "/queue?sidebarIssue=99999",
        HeaderMap::new(),
        "",
    )
    .await;
    assert_eq!(q_missing, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn admin_mutations_cascade_and_reset_restores_seed() {
    // Given a seeded Aikido extension
    let (mounted, _) = mount(sample_seed(), Vec::new(), &[]);

    // When closing issue group 777 via admin PATCH (cascading to issue 9001)
    let patch_resp = mounted
        .handle_admin(
            Method::PATCH,
            &["issue-groups".to_owned(), "777".to_owned()],
            Query::default(),
            HeaderMap::new(),
            Bytes::from_static(br#"{"status":"closed","group_status":"pull_request_merged"}"#),
        )
        .await;
    assert_eq!(patch_resp.status(), StatusCode::OK);

    // Then both /open-issue-groups and /issues/export?filter_status=open return []
    let (_, _, open_groups) = send(
        &mounted,
        Method::GET,
        "/api/public/v1/open-issue-groups?filter_code_repo_id=42",
        bearer_headers("tok-1"),
        "",
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<Value>(&open_groups).unwrap(),
        json!([])
    );

    let (_, _, open_issues) = send(
        &mounted,
        Method::GET,
        "/api/public/v1/issues/export?format=json&filter_status=open&filter_code_repo_id=42",
        bearer_headers("tok-1"),
        "",
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<Value>(&open_issues).unwrap(),
        json!([])
    );

    // When resetting Aikido state -> seeded group and issue come back open
    mounted.reset().unwrap();
    let (_, _, restored) = send(
        &mounted,
        Method::GET,
        "/api/public/v1/open-issue-groups?filter_code_repo_id=42",
        bearer_headers("tok-1"),
        "",
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<Value>(&restored)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn env_client_shortcut_and_token_ttl_validation() {
    // Given an Aikido extension configured via env vars with no OAuth seed entry
    let (mounted, _) = mount(
        Vec::new(),
        Vec::new(),
        &[
            ("HUBDOUBLE_EXT_AIKIDO_CLIENT_ID", "env-cid"),
            ("HUBDOUBLE_EXT_AIKIDO_CLIENT_SECRET", "env-sec"),
            ("HUBDOUBLE_EXT_AIKIDO_TOKEN_TTL_SECONDS", "120"),
        ],
    );

    // When exchanging credentials at /api/oauth/token
    let (status, _, bytes) = send(
        &mounted,
        Method::POST,
        "/api/oauth/token",
        basic_headers("env-cid", "env-sec", "application/json"),
        r#"{"grant_type":"client_credentials"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["expires_in"], 120);

    // When invalid env configurations are passed to factory().build
    let build_with = |env: &[(&str, &str)]| {
        let clock = Arc::new(ManualClock::new(Timestamp::SEED));
        let github: Arc<dyn GitHubCatalog> = Arc::new(StubGitHub {
            repos: Vec::new(),
            base_url: "http://hubdouble:8000".to_owned(),
            web_url: "https://github.com".to_owned(),
        });
        let config = ExtConfig {
            name: crate::NAME,
            addr: "127.0.0.1:0".parse().unwrap(),
            base_url: "http://127.0.0.1:8001".to_owned(),
            seed: None,
            max_body_bytes: 1024 * 1024,
        };
        let lookup = |k: &str| {
            env.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        };
        factory().build(ExtInit {
            config,
            clock,
            env: &lookup,
            github,
        })
    };

    assert!(matches!(
        build_with(&[("HUBDOUBLE_EXT_AIKIDO_CLIENT_ID", "only-id")]),
        Err(hubdouble_ext::ExtError::Config { .. })
    ));
    assert!(matches!(
        build_with(&[("HUBDOUBLE_EXT_AIKIDO_CLIENT_SECRET", "only-sec")]),
        Err(hubdouble_ext::ExtError::Config { .. })
    ));
    assert!(matches!(
        build_with(&[("HUBDOUBLE_EXT_AIKIDO_TOKEN_TTL_SECONDS", "0")]),
        Err(hubdouble_ext::ExtError::Config { .. })
    ));
}

#[tokio::test]
async fn seed_resolves_code_repo_refs() {
    // Given two branches of octo-org/app and one single-branch repo octo-org/solo
    let (mounted, _) = mount(
        vec![
            seed_entry(
                1,
                "aikido_oauth_client",
                json!({ "client_id": "c", "client_secret": "s", "tokens": [{ "token": "t" }] }),
            ),
            seed_entry(
                2,
                "aikido_code_repo",
                json!({ "id": 10, "name": "app", "project": "octo-org", "url": "https://github.com/octo-org/app", "branch": "main" }),
            ),
            seed_entry(
                3,
                "aikido_code_repo",
                json!({ "id": 11, "name": "app", "project": "octo-org", "url": "https://github.com/octo-org/app", "branch": "release" }),
            ),
            seed_entry(
                4,
                "aikido_code_repo",
                json!({ "id": 12, "name": "solo", "project": "octo-org", "url": "https://github.com/octo-org/solo", "branch": "main" }),
            ),
            seed_entry(
                5,
                "aikido_issue_group",
                json!({ "id": 100, "code_repo": "octo-org/app@release", "title": "v1", "type": "sast", "severity": "high" }),
            ),
            seed_entry(
                6,
                "aikido_issue_group",
                json!({ "id": 101, "code_repo": "octo-org/solo", "title": "v2", "type": "iac", "severity": "low" }),
            ),
        ],
        Vec::new(),
        &[],
    );

    // Then code_repo references resolve to the expected code_repo_id
    let (_, _, g11) = get_json(
        &mounted,
        "/api/public/v1/open-issue-groups?filter_code_repo_id=11",
        "t",
    )
    .await;
    assert_eq!(g11[0]["id"], 100);
    let (_, _, g12) = get_json(
        &mounted,
        "/api/public/v1/open-issue-groups?filter_code_repo_id=12",
        "t",
    )
    .await;
    assert_eq!(g12[0]["id"], 101);
}

#[test]
fn seed_rejects_missing_github_repo_ambiguous_ref_and_duplicate_clients() {
    // Given a helper that loads a candidate seed into a fresh Aikido extension
    let try_seed = |entries: Vec<SeedEntry>| {
        let clock = Arc::new(ManualClock::new(Timestamp::SEED));
        let github: Arc<dyn GitHubCatalog> = Arc::new(StubGitHub {
            repos: Vec::new(),
            base_url: "http://hubdouble:8000".to_owned(),
            web_url: "https://github.com".to_owned(),
        });
        let config = ExtConfig {
            name: crate::NAME,
            addr: "127.0.0.1:0".parse().unwrap(),
            base_url: "http://127.0.0.1:8001".to_owned(),
            seed: None,
            max_body_bytes: 1024 * 1024,
        };
        let lookup = |_: &str| None;
        let ext = factory()
            .build(ExtInit {
                config: config.clone(),
                clock: clock.clone(),
                env: &lookup,
                github: Arc::clone(&github),
            })
            .unwrap();
        MountedExtension::new(ext, config, clock, github, None).load_seed(entries, &lookup)
    };

    assert!(
        try_seed(vec![seed_entry(
            1,
            "aikido_code_repo",
            json!({ "github_repo": "octo-org/missing" }),
        )])
        .is_err()
    );
    assert!(
        try_seed(vec![
            seed_entry(
                1,
                "aikido_oauth_client",
                json!({ "client_id": "dup", "client_secret": "a" }),
            ),
            seed_entry(
                2,
                "aikido_oauth_client",
                json!({ "client_id": "dup", "client_secret": "b" }),
            ),
        ])
        .is_err()
    );
    assert!(try_seed(vec![
        seed_entry(
            1,
            "aikido_code_repo",
            json!({ "id": 1, "name": "dup", "project": "octo-org", "url": "https://github.com/octo-org/dup", "branch": "main" }),
        ),
        seed_entry(
            2,
            "aikido_code_repo",
            json!({ "id": 2, "name": "dup", "project": "octo-org", "url": "https://github.com/octo-org/dup", "branch": "dev" }),
        ),
        seed_entry(
            3,
            "aikido_issue_group",
            json!({ "code_repo": "octo-org/dup", "title": "ambig", "type": "sast", "severity": "low" }),
        ),
    ])
    .is_err());
}

#[test]
fn deleting_repo_cleans_cross_repo_issue_index() {
    // Given repo 1 with group 10 and an issue 100 explicitly linked to repo 2
    let mut state = crate::state::AikidoState::default();
    for id in [1, 2] {
        state
            .insert_repo(crate::CodeRepo {
                id,
                name: format!("r{id}"),
                project: "octo-org".to_owned(),
                provider: "github".to_owned(),
                url: format!("https://github.com/octo-org/r{id}"),
                branch: "main".to_owned(),
                active: true,
            })
            .unwrap();
    }
    state
        .insert_group(crate::IssueGroup {
            id: 10,
            code_repo_id: 1,
            title: "g".to_owned(),
            description: String::new(),
            kind: "sast".to_owned(),
            severity: "high".to_owned(),
            severity_score: 80.0,
            group_status: "open".to_owned(),
            status: crate::LifecycleStatus::Open,
            how_to_fix: String::new(),
            related_cve_ids: Vec::new(),
        })
        .unwrap();
    state
        .insert_issue(crate::Issue {
            id: 100,
            group_id: 10,
            code_repo_id: 2,
            code_repo_branch_name: "main".to_owned(),
            status: crate::LifecycleStatus::Open,
            affected_file: None,
            affected_package: None,
            start_line: None,
            cve_id: None,
            installed_version: None,
            patched_versions: Vec::new(),
            exploitability: None,
        })
        .unwrap();

    // When repo 1 is deleted
    state.delete_repo(1).unwrap();

    // Then issue 100 is also removed from repo 2's issues_by_repo index
    assert!(
        state
            .issues_by_repo
            .get(&2)
            .is_none_or(|ids| !ids.contains(&100))
    );
}

#[tokio::test]
async fn oauth_basic_decodes_rfc6749_form_escaped_credentials_and_prunes_expired_tokens() {
    // Given an OAuth client whose credentials include +, /, =, and % and a 60s token TTL
    let (mounted, clock) = mount(
        vec![SeedEntry {
            position: 1,
            kind: "aikido_oauth_client",
            body: json!({
                "client_id": "client+id/1=2%3",
                "client_secret": "sec+ret/a=b%c",
                "token_ttl_seconds": 60
            }),
        }],
        vec![],
        &[],
    );

    // When requesting a token using RFC 6749 §2.3.1 URL-encoded HTTP Basic credentials
    let escaped_basic = STANDARD.encode("client%2Bid%2F1%3D2%253:sec%2Bret%2Fa%3Db%25c");
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Basic {escaped_basic}")).unwrap(),
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let (status, _, first_bytes) = send(
        &mounted,
        Method::POST,
        "/api/oauth/token",
        headers.clone(),
        r#"{"grant_type":"client_credentials"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first_tok = serde_json::from_slice::<Value>(&first_bytes).unwrap()["access_token"]
        .as_str()
        .unwrap()
        .to_owned();

    // When the clock advances past expiry and another token is minted
    clock.advance(61);
    let (status2, _, _) = send(
        &mounted,
        Method::POST,
        "/api/oauth/token",
        headers,
        r#"{"grant_type":"client_credentials"}"#,
    )
    .await;
    assert_eq!(status2, StatusCode::OK);

    // Then the expired token returns 401 and was reclaimed from state (active_tokens == 1)
    let (old_status, _, _) =
        get_json(&mounted, "/api/public/v1/repositories/code", &first_tok).await;
    assert_eq!(old_status, StatusCode::UNAUTHORIZED);
    let state_resp = mounted
        .handle_admin(
            Method::GET,
            &["state".to_owned()],
            Query::default(),
            HeaderMap::new(),
            Bytes::new(),
        )
        .await;
    let state_bytes = state_resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&state_bytes).unwrap()["active_tokens"],
        1
    );

    // When requesting a token using raw HTTP Basic credentials containing +, /, =, and %
    let raw_basic = STANDARD.encode("client+id/1=2%3:sec+ret/a=b%c");
    let mut raw_headers = HeaderMap::new();
    raw_headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Basic {raw_basic}")).unwrap(),
    );
    raw_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let (raw_status, _, _) = send(
        &mounted,
        Method::POST,
        "/api/oauth/token",
        raw_headers,
        r#"{"grant_type":"client_credentials"}"#,
    )
    .await;
    assert_eq!(raw_status, StatusCode::OK);

    // When advancing past expiry and resetting, expired tokens are pruned too
    clock.advance(61);
    mounted.reset().unwrap();
    let after_reset = mounted
        .handle_admin(
            Method::GET,
            &["state".to_owned()],
            Query::default(),
            HeaderMap::new(),
            Bytes::new(),
        )
        .await;
    let reset_bytes = after_reset.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&reset_bytes).unwrap()["active_tokens"],
        0
    );
}

#[test]
fn config_and_seed_reject_overflowing_token_ttl() {
    use hubdouble_ext::ExtError;

    // Given an overflowing HUBDOUBLE_EXT_AIKIDO_TOKEN_TTL_SECONDS
    let clock = Arc::new(ManualClock::new(Timestamp::SEED));
    let github: Arc<dyn GitHubCatalog> = Arc::new(StubGitHub {
        repos: Vec::new(),
        base_url: "http://127.0.0.1:8000".to_owned(),
        web_url: "https://github.com".to_owned(),
    });
    let config = ExtConfig {
        name: crate::NAME,
        addr: "127.0.0.1:0".parse().unwrap(),
        base_url: "http://127.0.0.1:8001".to_owned(),
        seed: None,
        max_body_bytes: 1024 * 1024,
    };
    let huge = i64::MAX.to_string();
    let env = |name: &str| (name == "HUBDOUBLE_EXT_AIKIDO_TOKEN_TTL_SECONDS").then(|| huge.clone());
    assert!(matches!(
        factory().build(ExtInit {
            config: config.clone(),
            clock: clock.clone(),
            env: &env,
            github: Arc::clone(&github),
        }),
        Err(ExtError::Config { .. })
    ));

    // Given a seed entry with an overflowing token_ttl_seconds
    let ext = factory()
        .build(ExtInit {
            config: config.clone(),
            clock: clock.clone(),
            env: &|_| None,
            github: Arc::clone(&github),
        })
        .unwrap();
    let mounted = MountedExtension::new(ext, config, clock, github, None);
    let err = mounted
        .load_seed(
            vec![SeedEntry {
                position: 1,
                kind: "aikido_oauth_client",
                body: json!({
                    "client_id": "cid",
                    "client_secret": "sec",
                    "token_ttl_seconds": i64::MAX
                }),
            }],
            &|_| None,
        )
        .unwrap_err();
    assert!(matches!(err, ExtError::Seed(_)));
}

#[tokio::test]
async fn aikido_reset_rejects_invalid_query_params_with_422() {
    // Given a seeded Aikido extension with an active token
    let (mounted, _) = mount(
        vec![seed_entry(
            1,
            "aikido_oauth_client",
            json!({ "client_id": "cid", "client_secret": "csec" }),
        )],
        Vec::new(),
        &[],
    );
    let (status, _, bytes) = send(
        &mounted,
        Method::POST,
        "/api/oauth/token",
        basic_headers("cid", "csec", "application/json"),
        r#"{"grant_type":"client_credentials"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tok = serde_json::from_slice::<Value>(&bytes).unwrap()["access_token"]
        .as_str()
        .unwrap()
        .to_owned();

    // When calling reset with an invalid, duplicate, or unknown query parameter
    for query in [
        "revoke_tokens=1",
        "revoke_token=true",
        "revoke_tokens=garbage&revoke_tokens=true",
        "revoke_tokens=true&revoke_tokens=false",
    ] {
        let resp = mounted
            .handle_admin(
                Method::POST,
                &["reset".to_owned()],
                Query::parse(query),
                HeaderMap::new(),
                Bytes::new(),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    // Then the existing token remains valid
    let (status, _, _) = get_json(&mounted, "/api/public/v1/repositories/code", &tok).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn patch_repo_and_group_reject_blank_required_fields_with_422() {
    // Given a seeded repo, issue group, and child issue
    let (mounted, _) = mount(
        vec![
            seed_entry(
                1,
                "aikido_code_repo",
                json!({
                    "id": 10,
                    "name": "acme-app",
                    "project": "acme",
                    "url": "https://github.com/acme/acme-app"
                }),
            ),
            seed_entry(
                2,
                "aikido_issue_group",
                json!({
                    "id": 20,
                    "code_repo_id": 10,
                    "title": "High vuln",
                    "type": "open_source",
                    "severity": "high"
                }),
            ),
            seed_entry(
                3,
                "aikido_issue",
                json!({ "id": 30, "group_id": 20, "status": "open" }),
            ),
        ],
        Vec::new(),
        &[],
    );

    // When patching code-repos or issue-groups with empty or whitespace-only required fields
    for payload in [r#"{"name":""}"#, r#"{"project":"   "}"#, r#"{"url":"\t"}"#] {
        let resp = mounted
            .handle_admin(
                Method::PATCH,
                &["code-repos".to_owned(), "10".to_owned()],
                Query::default(),
                HeaderMap::new(),
                Bytes::from(payload),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    for payload in [
        r#"{"title":"","status":"closed"}"#,
        r#"{"type":"  ","status":"closed"}"#,
        r#"{"severity":"","status":"closed"}"#,
    ] {
        let resp = mounted
            .handle_admin(
                Method::PATCH,
                &["issue-groups".to_owned(), "20".to_owned()],
                Query::default(),
                HeaderMap::new(),
                Bytes::from(payload),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    // Then repo, group, and child issue state remain untouched
    let state_resp = mounted
        .handle_admin(
            Method::GET,
            &["state".to_owned()],
            Query::default(),
            HeaderMap::new(),
            Bytes::new(),
        )
        .await;
    let state: Value =
        serde_json::from_slice(&state_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(state["code_repos"][0]["name"], "acme-app");
    assert_eq!(state["issue_groups"][0]["severity"], "high");
    assert_eq!(state["issue_groups"][0]["status"], "open");
    assert_eq!(state["issues"][0]["status"], "open");
}

#[tokio::test]
async fn ambiguous_basic_credentials_matching_two_clients_return_401() {
    // Given two distinct OAuth clients whose raw and URL-decoded Basic representations collide
    let (mounted, _) = mount(
        vec![
            seed_entry(
                1,
                "aikido_oauth_client",
                json!({ "client_id": "client-prod", "client_secret": "secret-prod" }),
            ),
            seed_entry(
                2,
                "aikido_oauth_client",
                json!({ "client_id": "client%2Dprod", "client_secret": "secret%2Dprod" }),
            ),
        ],
        Vec::new(),
        &[],
    );

    // When requesting a token with Basic credentials that match both clients
    let (status, _, _) = send(
        &mounted,
        Method::POST,
        "/api/oauth/token",
        basic_headers("client%2Dprod", "secret%2Dprod", "application/json"),
        r#"{"grant_type":"client_credentials"}"#,
    )
    .await;

    // Then the ambiguous request is rejected with 401 instead of silently picking one client
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn oauth_token_form_body_with_invalid_utf8_percent_escape_returns_400() {
    // Given a seeded OAuth client
    let (mounted, _) = mount(
        vec![seed_entry(
            1,
            "aikido_oauth_client",
            json!({ "client_id": "client-prod", "client_secret": "secret-prod" }),
        )],
        Vec::new(),
        &[],
    );
    let mut form_headers = HeaderMap::new();
    form_headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/x-www-form-urlencoded"),
    );

    // When sending a valid form-encoded token request
    let (ok_status, _, _) = send(
        &mounted,
        Method::POST,
        "/api/oauth/token",
        form_headers.clone(),
        "grant_type=client_credentials&client_id=client-prod&client_secret=secret-prod",
    )
    .await;

    // Then it mints a token
    assert_eq!(ok_status, StatusCode::OK);

    // When sending a form-encoded token request with a non-UTF-8 percent escape
    let (bad_status, _, bad_bytes) = send(
        &mounted,
        Method::POST,
        "/api/oauth/token",
        form_headers,
        "grant_type=client_credentials&client_id=%FF&client_secret=secret-prod",
    )
    .await;

    // Then it is rejected with 400 invalid_request
    assert_eq!(bad_status, StatusCode::BAD_REQUEST);
    assert_eq!(
        serde_json::from_slice::<Value>(&bad_bytes).unwrap()["error"],
        "invalid_request"
    );
}
