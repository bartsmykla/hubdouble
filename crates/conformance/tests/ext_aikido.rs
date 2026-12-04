use http::{Method, StatusCode};
use hubdouble_testkit::{GoGithub, TestServer};
use serde_json::{Value, json};
use tempfile::TempDir;

#[expect(
    clippy::unwrap_used,
    reason = "test helper fails loudly on unexpected OAuth HTTP response"
)]
async fn mint_token(client: &reqwest::Client, origin: &str, id: &str, secret: &str) -> String {
    let resp = client
        .post(format!("{origin}/api/oauth/token"))
        .basic_auth(id, Some(secret))
        .json(&json!({ "grant_type": "client_credentials" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["token_type"], "Bearer");
    assert!(body["expires_in"].as_i64().unwrap() > 0);
    body["access_token"].as_str().unwrap().to_owned()
}

async fn seed_sync_server() -> TestServer {
    TestServer::builder()
        .frame(hubdouble_api::register_all)
        .extension(hubdouble_ext_aikido::factory())
        .env("TEST_AIKIDO_CLIENT_ID", "aikido-client")
        .env("TEST_AIKIDO_CLIENT_SECRET", "top-secret-123")
        .entry(json!({
            "kind": "user",
            "login": "dev-user",
            "tokens": [{ "token": "ghp_0123456789abcdef0123456789abcdef0123" }]
        }))
        .entry(json!({ "kind": "org", "login": "octo-org" }))
        .entry(json!({
            "kind": "repository",
            "owner": "octo-org",
            "name": "local-e2e",
            "visibility": "private",
            "default_branch": "main",
            "collaborators": [{ "login": "dev-user", "permission": "write" }],
            "files": { "go.mod": "module example.com/e2e\n" }
        }))
        .entry(json!({
            "kind": "aikido_oauth_client",
            "client_id": "{{env \"TEST_AIKIDO_CLIENT_ID\"}}",
            "client_secret": "{{env \"TEST_AIKIDO_CLIENT_SECRET\"}}"
        }))
        .entry(json!({
            "kind": "aikido_code_repo",
            "id": 42,
            "github_repo": "octo-org/local-e2e"
        }))
        .entry(json!({
            "kind": "aikido_issue_group",
            "id": 777,
            "code_repo_id": 42,
            "title": "golang.org/x/net",
            "description": "Outdated golang.org/x/net has a known high-severity vulnerability.",
            "type": "open_source",
            "severity": "high",
            "severity_score": 82.0,
            "group_status": "open",
            "how_to_fix": "Upgrade golang.org/x/net to v0.38.0 or later.",
            "related_cve_ids": ["CVE-2025-22872"]
        }))
        .entry(json!({
            "kind": "aikido_issue_group",
            "id": 778,
            "code_repo_id": 42,
            "title": "AWS Secret Key",
            "type": "leaked_secret",
            "severity": "critical",
            "severity_score": 98.0,
            "group_status": "pull_request_open"
        }))
        .entry(json!({
            "kind": "aikido_issue_group",
            "id": 779,
            "code_repo_id": 42,
            "title": "Outdated Go Runtime",
            "type": "eol",
            "severity": "medium",
            "group_status": "pull_request_merged"
        }))
        .entry(json!({
            "kind": "aikido_issue",
            "id": 9001,
            "group_id": 777,
            "affected_file": "go.mod",
            "affected_package": "golang.org/x/net",
            "start_line": 12,
            "cve_id": "CVE-2025-22872",
            "installed_version": "0.35.0",
            "patched_versions": ["0.38.0"],
            "exploitability": "known_exploit"
        }))
        .start()
        .await
}

#[tokio::test]
async fn sync_flow_and_github_repo_cross_reference() {
    // Given a unified seed with a GitHub repo and linked Aikido repo, diverse issue groups, and issues
    let server = seed_sync_server().await;

    // When both GitHub and Aikido origins are called concurrently
    let gh = GoGithub::new(&server).with_token("ghp_0123456789abcdef0123456789abcdef0123");
    let gh_repo = gh.get("/repos/octo-org/local-e2e").await;
    assert_eq!(gh_repo.status, StatusCode::OK);

    let origin = server.extension_origin("aikido").unwrap();
    assert!(!origin.ends_with('/'));
    let http = reqwest::Client::new();
    let token = mint_token(&http, origin, "aikido-client", "top-secret-123").await;

    let repos: Value = http
        .get(format!(
            "{origin}/api/public/v1/repositories/code?page=0&per_page=200&filter_name=local-e2e"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(repos.as_array().unwrap().len(), 1);
    assert_eq!(
        repos[0],
        json!({
            "id": 42,
            "name": "local-e2e",
            "project": "octo-org",
            "provider": "github",
            "url": format!("{}/octo-org/local-e2e", server.base),
            "branch": "main",
        })
    );

    let groups_resp = http
        .get(format!(
            "{origin}/api/public/v1/open-issue-groups?filter_code_repo_id=42&page=0&per_page=100"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(groups_resp.status(), StatusCode::OK);
    assert_eq!(
        groups_resp.headers().get("x-has-next-page").unwrap(),
        "false"
    );
    let groups: Value = groups_resp.json().await.unwrap();
    assert_eq!(groups.as_array().unwrap().len(), 3);
    assert_eq!(groups[0]["id"], 777);
    assert_eq!(groups[0]["related_cve_ids"], json!(["CVE-2025-22872"]));
    assert_eq!(groups[1]["type"], "leaked_secret");
    assert_eq!(groups[1]["group_status"], "pull_request_open");
    assert_eq!(groups[2]["group_status"], "pull_request_merged");

    let exported: Value = http
        .get(format!(
            "{origin}/api/public/v1/issues/export?format=json&filter_status=open&filter_code_repo_id=42"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        exported,
        json!([{
            "id": 9001,
            "group_id": 777,
            "code_repo_id": 42,
            "code_repo_branch_name": "main",
            "affected_file": "go.mod",
            "affected_package": "golang.org/x/net",
            "start_line": 12,
            "cve_id": "CVE-2025-22872",
            "installed_version": "0.35.0",
            "patched_versions": ["0.38.0"],
            "exploitability": "known_exploit"
        }])
    );
}

#[tokio::test]
async fn queue_deep_links_and_request_logs() {
    // Given a seeded Aikido server
    let server = seed_sync_server().await;
    let origin = server.extension_origin("aikido").unwrap();
    let http = reqwest::Client::new();
    let token = mint_token(&http, origin, "aikido-client", "top-secret-123").await;

    // When calling Aikido API endpoints and /queue deep links
    let _ = http
        .get(format!("{origin}/api/public/v1/open-issue-groups"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let _ = http
        .get(format!("{origin}/api/public/v1/issues/export?format=json"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();

    // Then /queue returns 200 for existing issues and 404 for unknown ones, and both logs record the calls
    assert_eq!(
        http.get(format!("{origin}/queue?sidebarIssue=9001"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        http.get(format!("{origin}/queue?sidebarIssue=999999"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    let ext_log = server.admin_ext("aikido", Method::GET, "log", None).await;
    assert_eq!(ext_log.status, StatusCode::OK);
    assert!(
        ext_log.json()["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| {
                e["path"] == "/api/public/v1/open-issue-groups"
                    && e["actor"] == "aikido-client"
                    && e["status"] == 200
            })
    );
    let unified = server.admin(Method::GET, "log", None).await;
    assert!(
        unified.json()["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["service"] == "aikido" && e["path"] == "/api/public/v1/issues/export")
    );
}

#[tokio::test]
async fn example_client_and_aikido_seeds_work_together() {
    // Given examples/client.yaml and examples/client-aikido.yaml loaded together
    let client_seed = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/client.yaml");
    let aikido_seed = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/client-aikido.yaml"
    );
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .extension(hubdouble_ext_aikido::factory())
        .seed_file(client_seed)
        .extension_seed_file("aikido", aikido_seed)
        .env(
            "HUBDOUBLE_APP_PUBLIC_KEY",
            hubdouble_testkit::fixture::APP_PUBLIC_KEY,
        )
        .env("HUBDOUBLE_APP_WEBHOOK_URL", "http://127.0.0.1:9/hook")
        .env("HUBDOUBLE_APP_WEBHOOK_SECRET", "example-seed-webhook")
        .env(
            "HUBDOUBLE_USER_TOKEN",
            hubdouble_testkit::fixture::ALICE_TOKEN,
        )
        .env("HUBDOUBLE_AIKIDO_CLIENT_ID", "aikido-example-id")
        .env("HUBDOUBLE_AIKIDO_CLIENT_SECRET", "aikido-example-secret")
        .start()
        .await;

    // When minting an Aikido token and listing code repositories
    let origin = server.extension_origin("aikido").unwrap();
    let http = reqwest::Client::new();
    let token = mint_token(&http, origin, "aikido-example-id", "aikido-example-secret").await;
    let repos: Value = http
        .get(format!("{origin}/api/public/v1/repositories/code"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Then the linked GitHub repo octo-org/e2e is resolved cleanly
    assert_eq!(repos.as_array().unwrap().len(), 1);
    assert_eq!(repos[0]["id"], 42);
    assert_eq!(repos[0]["project"], "octo-org");
    assert_eq!(repos[0]["name"], "e2e");
    assert_eq!(repos[0]["branch"], "main");
}

#[tokio::test]
async fn oauth_errors_form_encoding_expiry_revocation_and_reset_retention() {
    // Given an Aikido server with a short-TTL OAuth client
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .extension(hubdouble_ext_aikido::factory())
        .entry(json!({
            "kind": "aikido_oauth_client",
            "client_id": "cid",
            "client_secret": "sec",
            "token_ttl_seconds": 60
        }))
        .start()
        .await;
    let origin = server.extension_origin("aikido").unwrap();
    let http = reqwest::Client::new();

    // When credentials are wrong -> 401
    let bad_creds = http
        .post(format!("{origin}/api/oauth/token"))
        .basic_auth("cid", Some("nope"))
        .json(&json!({ "grant_type": "client_credentials" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_creds.status(), StatusCode::UNAUTHORIZED);

    // When grant_type is unsupported -> 400 (RFC 6749 §5.2)
    let bad_grant = http
        .post(format!("{origin}/api/oauth/token"))
        .basic_auth("cid", Some("sec"))
        .json(&json!({ "grant_type": "authorization_code" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_grant.status(), StatusCode::BAD_REQUEST);
    let bad_grant_body: Value = bad_grant.json().await.unwrap();
    assert_eq!(bad_grant_body["error"], "unsupported_grant_type");

    // When using form-urlencoded -> 200
    let form_ok = http
        .post(format!("{origin}/api/oauth/token"))
        .basic_auth("cid", Some("sec"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("grant_type=client_credentials")
        .send()
        .await
        .unwrap();
    assert_eq!(form_ok.status(), StatusCode::OK);
    let tok1 = form_ok.json::<Value>().await.unwrap()["access_token"]
        .as_str()
        .unwrap()
        .to_owned();

    // When calling protected API without token -> 401
    let no_auth = http
        .get(format!("{origin}/api/public/v1/repositories/code"))
        .send()
        .await
        .unwrap();
    assert_eq!(no_auth.status(), StatusCode::UNAUTHORIZED);

    // When global reset runs -> unexpired token for seeded client stays valid
    let reset = server.admin(Method::POST, "reset", None).await;
    assert_eq!(reset.status, StatusCode::NO_CONTENT);
    let after_reset = http
        .get(format!("{origin}/api/public/v1/repositories/code"))
        .bearer_auth(&tok1)
        .send()
        .await
        .unwrap();
    assert_eq!(after_reset.status(), StatusCode::OK);

    // When revoking tok1 via admin -> 401
    let revoke = server
        .admin_ext(
            "aikido",
            Method::POST,
            "tokens/revoke",
            Some(&json!({ "token": tok1 })),
        )
        .await;
    assert_eq!(revoke.status, StatusCode::NO_CONTENT);
    let revoked_call = http
        .get(format!("{origin}/api/public/v1/repositories/code"))
        .bearer_auth(&tok1)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked_call.status(), StatusCode::UNAUTHORIZED);

    // When minting a fresh token and advancing the manual clock past TTL -> 401
    let tok2 = mint_token(&http, origin, "cid", "sec").await;
    server.clock.advance(60);
    let expired_call = http
        .get(format!("{origin}/api/public/v1/repositories/code"))
        .bearer_auth(&tok2)
        .send()
        .await
        .unwrap();
    assert_eq!(expired_call.status(), StatusCode::UNAUTHORIZED);
}

async fn seed_large_export_server() -> TestServer {
    let mut builder = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .extension(hubdouble_ext_aikido::factory())
        .entry(json!({
            "kind": "aikido_oauth_client",
            "client_id": "cid",
            "client_secret": "sec",
            "tokens": [{ "token": "tok-large" }]
        }))
        .entry(json!({
            "kind": "aikido_code_repo",
            "id": 10,
            "name": "big-repo",
            "project": "octo-org",
            "url": "https://github.com/octo-org/big-repo",
            "branch": "main"
        }));
    for id in 1..=105 {
        builder = builder.entry(json!({
            "kind": "aikido_issue_group",
            "id": id,
            "code_repo_id": 10,
            "title": format!("group-{id}"),
            "type": "open_source",
            "severity": "high"
        }));
    }
    for id in 1..=1_000 {
        builder = builder.entry(json!({
            "kind": "aikido_issue",
            "id": id,
            "group_id": 1,
            "code_repo_id": 10,
            "affected_file": format!("pkg/file_{id}.go"),
            "affected_package": "golang.org/x/net",
            "start_line": id,
            "cve_id": "CVE-2025-22872",
            "installed_version": "0.35.0",
            "patched_versions": ["0.38.0"],
            "exploitability": "known_exploit"
        }));
    }
    builder.start().await
}

#[tokio::test]
async fn pagination_boundaries_and_large_chunked_export() {
    // Given 105 open issue groups and 1000 open issues on repo 10
    let server = seed_large_export_server().await;
    let origin = server.extension_origin("aikido").unwrap();
    let http = reqwest::Client::new();

    // When paging through open-issue-groups
    let p0 = http
        .get(format!(
            "{origin}/api/public/v1/open-issue-groups?filter_code_repo_id=10&page=0&per_page=100"
        ))
        .bearer_auth("tok-large")
        .send()
        .await
        .unwrap();
    assert_eq!(p0.headers().get("x-has-next-page").unwrap(), "true");
    assert_eq!(
        p0.json::<Value>().await.unwrap().as_array().unwrap().len(),
        100
    );

    let p1 = http
        .get(format!(
            "{origin}/api/public/v1/open-issue-groups?filter_code_repo_id=10&page=1&per_page=100"
        ))
        .bearer_auth("tok-large")
        .send()
        .await
        .unwrap();
    assert_eq!(p1.headers().get("x-has-next-page").unwrap(), "false");
    assert_eq!(
        p1.json::<Value>().await.unwrap().as_array().unwrap().len(),
        5
    );

    let p2 = http
        .get(format!(
            "{origin}/api/public/v1/open-issue-groups?filter_code_repo_id=10&page=2&per_page=100"
        ))
        .bearer_auth("tok-large")
        .send()
        .await
        .unwrap();
    assert_eq!(p2.headers().get("x-has-next-page").unwrap(), "false");
    assert_eq!(p2.json::<Value>().await.unwrap(), json!([]));

    // When exporting all 1000 issues via lazy chunked streaming
    let mut export = http
        .get(format!(
            "{origin}/api/public/v1/issues/export?format=json&filter_status=open&filter_code_repo_id=10"
        ))
        .bearer_auth("tok-large")
        .send()
        .await
        .unwrap();
    assert_eq!(export.status(), StatusCode::OK);
    assert_eq!(
        export
            .headers()
            .get(reqwest::header::TRANSFER_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("chunked")
    );
    let mut raw = Vec::new();
    let mut chunk_count = 0usize;
    while let Some(chunk) = export.chunk().await.unwrap() {
        chunk_count += 1;
        raw.extend_from_slice(&chunk);
    }
    assert!(
        chunk_count > 1,
        "expected multi-chunk stream, got {chunk_count}"
    );
    let items: Value = serde_json::from_slice(&raw).unwrap();
    let arr = items.as_array().unwrap();
    assert_eq!(arr.len(), 1_000);
    assert_eq!(arr[0]["id"], 1);
    assert_eq!(arr[999]["id"], 1_000);
}

async fn seed_fault_server() -> TestServer {
    TestServer::builder()
        .frame(hubdouble_api::register_all)
        .extension(hubdouble_ext_aikido::factory())
        .entry(json!({
            "kind": "aikido_oauth_client",
            "client_id": "cid",
            "client_secret": "sec",
            "tokens": [{ "token": "tok-f" }]
        }))
        .entry(json!({
            "kind": "aikido_code_repo",
            "id": 1,
            "name": "repo-1",
            "project": "octo-org",
            "url": "https://github.com/octo-org/repo-1"
        }))
        .entry(json!({
            "kind": "aikido_issue_group",
            "id": 100,
            "code_repo_id": 1,
            "title": "pkg",
            "type": "open_source",
            "severity": "high"
        }))
        .start()
        .await
}

#[tokio::test]
async fn fault_injection_rate_limits_and_query_scoped_errors() {
    // Given an Aikido server with one repo and one open group
    let server = seed_fault_server().await;
    let origin = server.extension_origin("aikido").unwrap();
    let http = reqwest::Client::new();

    // When injecting 429 with numeric and HTTP-date Retry-After headers
    for retry_after in ["15", "Wed, 21 Oct 2026 07:28:00 GMT"] {
        let added = server
            .admin_ext(
                "aikido",
                Method::POST,
                "faults",
                Some(&json!({
                    "path": "/api/public/v1/open-issue-groups",
                    "status": 429,
                    "headers": { "Retry-After": retry_after },
                    "body": { "error": "rate_limited" },
                    "count": 1
                })),
            )
            .await;
        assert_eq!(added.status, StatusCode::CREATED);
        let resp = http
            .get(format!("{origin}/api/public/v1/open-issue-groups"))
            .bearer_auth("tok-f")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            resp.headers().get("retry-after").unwrap().to_str().unwrap(),
            retry_after
        );
    }

    // When injecting a query-scoped 503 failing only page=1 while page=0 succeeds
    server
        .admin_ext(
            "aikido",
            Method::POST,
            "faults",
            Some(&json!({
                "path": "/api/public/v1/open-issue-groups",
                "query": { "page": "1" },
                "status": 503,
                "count": 1
            })),
        )
        .await;
    assert_eq!(
        http.get(format!("{origin}/api/public/v1/open-issue-groups?page=0"))
            .bearer_auth("tok-f")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        http.get(format!("{origin}/api/public/v1/open-issue-groups?page=1"))
            .bearer_auth("tok-f")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn fault_injection_malformed_truncation_abort_and_oversized_payload() {
    // Given an Aikido server with one repo
    let server = seed_fault_server().await;
    let origin = server.extension_origin("aikido").unwrap();
    let http = reqwest::Client::new();

    // When injecting a malformed JSON override
    server
        .admin_ext(
            "aikido",
            Method::POST,
            "faults",
            Some(&json!({
                "path": "/api/public/v1/repositories/code",
                "status": 200,
                "body": "{\"broken\":",
                "count": 1
            })),
        )
        .await;
    let malformed = http
        .get(format!("{origin}/api/public/v1/repositories/code"))
        .bearer_auth("tok-f")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), StatusCode::OK);
    assert!(malformed.json::<Value>().await.is_err());

    // When injecting body-level truncation (valid HTTP framing, truncated JSON)
    server
        .admin_ext(
            "aikido",
            Method::POST,
            "faults",
            Some(&json!({
                "path": "/api/public/v1/repositories/code",
                "truncate_bytes": 10,
                "count": 1
            })),
        )
        .await;
    let truncated = http
        .get(format!("{origin}/api/public/v1/repositories/code"))
        .bearer_auth("tok-f")
        .send()
        .await
        .unwrap();
    assert_eq!(truncated.status(), StatusCode::OK);
    let raw = truncated.bytes().await.unwrap();
    assert_eq!(raw.len(), 10);
    assert!(serde_json::from_slice::<Value>(&raw).is_err());

    // When injecting a transport-level mid-stream abort (client body read fails)
    server
        .admin_ext(
            "aikido",
            Method::POST,
            "faults",
            Some(&json!({
                "path": "/api/public/v1/repositories/code",
                "abort_after_bytes": 8,
                "count": 1
            })),
        )
        .await;
    let aborted = http
        .get(format!("{origin}/api/public/v1/repositories/code"))
        .bearer_auth("tok-f")
        .send()
        .await
        .unwrap();
    assert_eq!(aborted.status(), StatusCode::OK);
    assert!(aborted.bytes().await.is_err());

    // When injecting an oversized generated JSON payload
    server
        .admin_ext(
            "aikido",
            Method::POST,
            "faults",
            Some(&json!({
                "path": "/api/public/v1/issues/export",
                "status": 200,
                "body_fill_bytes": 262_144,
                "count": 1
            })),
        )
        .await;
    let big = http
        .get(format!("{origin}/api/public/v1/issues/export?format=json"))
        .bearer_auth("tok-f")
        .send()
        .await
        .unwrap();
    assert_eq!(big.status(), StatusCode::OK);
    assert_eq!(big.bytes().await.unwrap().len(), 262_144);
}

#[tokio::test]
async fn separate_extension_seed_admin_crud_and_reset() {
    // Given an Aikido seed loaded via HUBDOUBLE_EXT_AIKIDO_SEED alongside the shared seed
    let dir = TempDir::new().unwrap();
    let ext_seed = dir.path().join("aikido.yaml");
    std::fs::write(
        &ext_seed,
        r#"
- kind: aikido_oauth_client
  client_id: file-client
  client_secret: '{{env "EXT_SECRET"}}'
  tokens:
    - token: tok-file
- kind: aikido_code_repo
  id: 50
  name: from-ext-file
  project: octo-org
  url: https://github.com/octo-org/from-ext-file
"#,
    )
    .unwrap();
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .extension(hubdouble_ext_aikido::factory())
        .extension_seed_file("aikido", &ext_seed)
        .env("EXT_SECRET", "from-env")
        .start()
        .await;

    // When creating a repo via POST /_hubdouble/{kind}, then a group and issue via admin CRUD
    let created_repo = server
        .admin(
            Method::POST,
            "aikido_code_repo",
            Some(&json!({
                "name": "added-live",
                "project": "octo-org",
                "url": "https://github.com/octo-org/added-live"
            })),
        )
        .await;
    assert_eq!(created_repo.status, StatusCode::CREATED);
    let new_repo_id = created_repo.json()["id"].as_i64().unwrap();
    assert!(new_repo_id > 50);

    let created_group = server
        .admin_ext(
            "aikido",
            Method::POST,
            "issue-groups",
            Some(&json!({
                "code_repo_id": new_repo_id,
                "title": "live-vuln",
                "type": "sast",
                "severity": "medium"
            })),
        )
        .await;
    assert_eq!(created_group.status, StatusCode::CREATED);
    let group_id = created_group.json()["id"].as_i64().unwrap();

    let created_issue = server
        .admin_ext(
            "aikido",
            Method::POST,
            "issues",
            Some(&json!({
                "group_id": group_id,
                "affected_file": "main.go",
                "start_line": 42
            })),
        )
        .await;
    assert_eq!(created_issue.status, StatusCode::CREATED);

    let state = server.admin_ext("aikido", Method::GET, "state", None).await;
    assert_eq!(state.status, StatusCode::OK);
    assert_eq!(state.json()["code_repos"].as_array().unwrap().len(), 2);

    // When resetting globally (without HUBDOUBLE_SEED) -> 204 and Aikido restores from aikido.yaml
    let global_reset = server.admin(Method::POST, "reset", None).await;
    assert_eq!(global_reset.status, StatusCode::NO_CONTENT);
    let after = server.admin_ext("aikido", Method::GET, "state", None).await;
    assert_eq!(after.json()["code_repos"].as_array().unwrap().len(), 1);
    assert_eq!(after.json()["code_repos"][0]["id"], 50);

    let post_reset_repo = server
        .admin_ext(
            "aikido",
            Method::POST,
            "code-repos",
            Some(&json!({
                "name": "post-reset",
                "project": "octo-org",
                "url": "https://github.com/octo-org/post-reset"
            })),
        )
        .await;
    assert_eq!(post_reset_repo.status, StatusCode::CREATED);
    assert!(post_reset_repo.json()["id"].as_i64().unwrap() > new_repo_id);
}

#[tokio::test]
async fn admin_discovery_probes_log_wait_fault_delete_and_error_codes() {
    // Given a seeded Aikido server
    let server = seed_sync_server().await;
    let origin = server.extension_origin("aikido").unwrap().to_owned();
    let http = reqwest::Client::new();
    let token = mint_token(&http, &origin, "aikido-client", "top-secret-123").await;

    // When querying /healthz, /readyz, and /_hubdouble/extensions discovery endpoints
    for url in [
        format!("{}/healthz", server.base),
        format!("{}/readyz", server.base),
        format!("{origin}/healthz"),
        format!("{origin}/readyz"),
    ] {
        assert_eq!(http.get(url).send().await.unwrap().status(), StatusCode::OK);
    }
    let ext_list = server.admin(Method::GET, "extensions", None).await;
    assert_eq!(ext_list.status, StatusCode::OK);
    assert_eq!(ext_list.json()[0]["name"], "aikido");
    assert_eq!(ext_list.json()[0]["enabled"], true);

    let ext_one = server.admin_ext("aikido", Method::GET, "", None).await;
    assert_eq!(ext_one.status, StatusCode::OK);
    assert_eq!(ext_one.json()["name"], "aikido");

    // When waiting on /_hubdouble/extensions/aikido/log/wait while a matching request runs
    let repos_path = "/api/public/v1/repositories/code";
    let wait_query = format!("log/wait?after=0&match={repos_path}");
    let (waited_ext, waited_unified, ()) = tokio::join!(
        server.admin_ext("aikido", Method::GET, &wait_query, None),
        server.admin(Method::GET, &wait_query, None),
        async {
            let _ = http
                .get(format!("{origin}{repos_path}"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap();
        }
    );
    assert_eq!(waited_ext.status, StatusCode::OK);
    assert_eq!(waited_ext.json()["path"], repos_path);
    assert_eq!(waited_unified.status, StatusCode::OK);
    assert_eq!(waited_unified.json()["service"], "aikido");

    // When adding, deleting by ID, and exercising 408/500/502/503 faults
    let f_del = server
        .admin_ext(
            "aikido",
            Method::POST,
            "faults",
            Some(&json!({ "path": repos_path, "status": 500 })),
        )
        .await;
    let fid = f_del.json()["id"].as_u64().unwrap();
    let del = server
        .admin_ext("aikido", Method::DELETE, &format!("faults/{fid}"), None)
        .await;
    assert_eq!(del.status, StatusCode::NO_CONTENT);
    for code in [408u16, 500, 502, 503] {
        server
            .admin_ext(
                "aikido",
                Method::POST,
                "faults",
                Some(&json!({ "path": repos_path, "status": code, "count": 1 })),
            )
            .await;
        let resp = http
            .get(format!("{origin}{repos_path}"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), code);
    }
}

#[tokio::test]
async fn admin_http_patch_delete_null_clear_and_reset_revoke_tokens() {
    // Given a seeded Aikido server and an active OAuth token
    let server = seed_sync_server().await;
    let origin = server.extension_origin("aikido").unwrap();
    let http = reqwest::Client::new();
    let token = mint_token(&http, origin, "aikido-client", "top-secret-123").await;

    // When patching repo, group, and clearing nullable issue fields via HTTP admin routes
    let repo_patch = server
        .admin_ext(
            "aikido",
            Method::PATCH,
            "code-repos/42",
            Some(&json!({ "branch": "develop" })),
        )
        .await;
    assert_eq!(repo_patch.status, StatusCode::OK);
    assert_eq!(repo_patch.json()["branch"], "develop");

    let issue_patch = server
        .admin_ext(
            "aikido",
            Method::PATCH,
            "issues/9001",
            Some(&json!({ "cve_id": null, "start_line": null })),
        )
        .await;
    assert_eq!(issue_patch.status, StatusCode::OK);
    assert!(issue_patch.json()["cve_id"].is_null());
    assert!(issue_patch.json()["start_line"].is_null());

    // When deleting issue 9001 and issue group 778 via HTTP admin routes
    assert_eq!(
        server
            .admin_ext("aikido", Method::DELETE, "issues/9001", None)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        server
            .admin_ext("aikido", Method::DELETE, "issue-groups/778", None)
            .await
            .status,
        StatusCode::NO_CONTENT
    );

    // When resetting with ?revoke_tokens=true -> seeded state returns AND active token is revoked
    let reset = server
        .admin_ext("aikido", Method::POST, "reset?revoke_tokens=true", None)
        .await;
    assert_eq!(reset.status, StatusCode::NO_CONTENT);
    assert_eq!(
        http.get(format!("{origin}/api/public/v1/repositories/code"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Then minting a fresh token shows seeded branch and issue 9001 restored
    let fresh = mint_token(&http, origin, "aikido-client", "top-secret-123").await;
    let exported: Value = http
        .get(format!(
            "{origin}/api/public/v1/issues/export?format=json&filter_status=open&filter_code_repo_id=42"
        ))
        .bearer_auth(&fresh)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(exported.as_array().unwrap().len(), 1);
    assert_eq!(exported[0]["id"], 9001);
    assert_eq!(exported[0]["cve_id"], "CVE-2025-22872");
}

#[tokio::test]
async fn failed_extension_seed_rolls_back_github_store_atomically() {
    use std::sync::Arc;

    use hubdouble_ext::ExtConfig;
    use hubdouble_model::{Config, ManualClock, Timestamp};
    use hubdouble_server::Registries;
    use hubdouble_store::{Accounts, Counters, Sequence, Tokens};

    // Given a unified seed with a valid GitHub user+token and an invalid Aikido entry referencing a missing repo
    let dir = TempDir::new().unwrap();
    let seed_path = dir.path().join("bad.yaml");
    std::fs::write(
        &seed_path,
        "- kind: user\n  login: rolled-back-user\n  tokens:\n    - token: ghp_0123456789abcdef0123456789abcdef0123\n- kind: aikido_code_repo\n  github_repo: octo-org/does-not-exist\n",
    )
    .unwrap();
    let config = Config {
        addr: "127.0.0.1:0".parse().unwrap(),
        seed: Some(seed_path),
        ..Config::default()
    };
    let factory = hubdouble_ext_aikido::factory();
    let ext_cfg = ExtConfig {
        name: hubdouble_ext_aikido::NAME,
        addr: "127.0.0.1:0".parse().unwrap(),
        base_url: "http://127.0.0.1:8001".to_owned(),
        seed: None,
        max_body_bytes: config.max_body_bytes,
    };

    // When calling Admin::load_seed directly on a fresh Services instance
    let Registries {
        mut store,
        mut git,
        mut admin,
        ..
    } = Registries::new(hubdouble_api::register_all);
    let clock: Arc<dyn hubdouble_model::Clock> = Arc::new(ManualClock::new(Timestamp::SEED));
    git.clock(clock.clone());
    store.clock(clock.clone());
    let config = Arc::new(config);
    let store = store.build_with(config.clone());
    let hooks = hubdouble_hooks::Handle::start(store.clone(), clock.clone()).unwrap();
    let services = Arc::new(hubdouble_admin::Services {
        store: store.clone(),
        git: git.build(),
        hooks,
        clock: clock.clone(),
        config,
    });
    let github: Arc<dyn hubdouble_ext::GitHubCatalog> =
        Arc::new(hubdouble_ext::EmptyGitHubCatalog::default());
    let ext = factory
        .build(hubdouble_ext::ExtInit {
            config: ext_cfg.clone(),
            clock: clock.clone(),
            env: &|_| None,
            github: Arc::clone(&github),
        })
        .unwrap();
    let mounted = Arc::new(hubdouble_ext::MountedExtension::new(
        ext, ext_cfg, clock, github, None,
    ));
    admin.mount_extensions(vec![factory.info()], vec![mounted]);
    let err = admin.load_seed(&services, &|_| None).unwrap_err();
    assert_eq!(err.status, 422);

    // Then the GitHub store was rolled back cleanly: no user, no token, counters and seed ceiling untouched
    let (user_found, token_count, id_seq, id_seeded) = store
        .view(|tx| {
            let counters = tx.table::<Counters>();
            Ok((
                tx.table::<Accounts>()
                    .by_login("rolled-back-user")
                    .is_some(),
                tx.table::<Tokens>().iter().count(),
                counters.current(Sequence::Id),
                counters.is_seeded(1),
            ))
        })
        .unwrap();
    assert!(!user_found);
    assert_eq!(token_count, 0);
    assert_eq!(id_seq, 0);
    assert!(!id_seeded);
    services.hooks.shutdown().await;
}

struct FailingSeedExt;

impl hubdouble_ext::Extension for FailingSeedExt {
    fn info(&self) -> hubdouble_ext::ExtensionInfo {
        hubdouble_ext::ExtensionInfo {
            name: "failing",
            description: "always fails seed",
            default_port: 8099,
            seed_kinds: &["failing_item"],
            operations: &[],
            expose_health_probes: true,
        }
    }

    fn load_seed(
        &self,
        _entries: Vec<hubdouble_ext::SeedEntry>,
        _ctx: &hubdouble_ext::ExtSeedCtx<'_>,
    ) -> Result<(), hubdouble_ext::ExtError> {
        Err(hubdouble_ext::ExtError::seed(
            hubdouble_model::ApiError::unprocessable("boom"),
        ))
    }

    fn apply_admin_kind(
        &self,
        _kind: &str,
        _body: Value,
        _ctx: &hubdouble_ext::ExtSeedCtx<'_>,
    ) -> Result<Value, hubdouble_ext::ExtError> {
        Err(hubdouble_ext::ExtError::admin(
            hubdouble_model::ApiError::not_found(),
        ))
    }

    fn prepare_reset(&self) -> Result<hubdouble_ext::ResetCommit, hubdouble_ext::ExtError> {
        Ok(Box::new(|| {}))
    }

    fn handle(
        &self,
        _req: hubdouble_ext::ExtRequest,
    ) -> hubdouble_ext::ExtFuture<hubdouble_ext::ExtReply> {
        Box::pin(std::future::ready(hubdouble_ext::ExtReply::empty(
            StatusCode::NOT_FOUND,
        )))
    }

    fn handle_admin(
        &self,
        _req: hubdouble_ext::ExtAdminRequest,
    ) -> hubdouble_ext::ExtFuture<hubdouble_ext::ExtAdminResponse> {
        Box::pin(std::future::ready(hubdouble_ext::admin_error_response(
            &hubdouble_model::ApiError::not_found(),
        )))
    }
}

#[tokio::test]
async fn failed_later_extension_seed_rolls_back_earlier_aikido_and_github_state() {
    use std::sync::Arc;

    use hubdouble_ext::{ExtConfig, Extension};
    use hubdouble_model::{Config, ManualClock, Timestamp};
    use hubdouble_server::Registries;
    use hubdouble_store::Accounts;

    // Given a seed where GitHub user + Aikido repo succeed, followed by a failing second extension
    let dir = TempDir::new().unwrap();
    let seed_path = dir.path().join("multi.yaml");
    std::fs::write(
        &seed_path,
        "- kind: user\n  login: multi-ghost\n- kind: aikido_code_repo\n  id: 55\n  name: r\n  project: p\n  url: https://github.com/p/r\n- kind: failing_item\n  x: 1\n",
    )
    .unwrap();
    let config = Config {
        addr: "127.0.0.1:0".parse().unwrap(),
        seed: Some(seed_path),
        ..Config::default()
    };
    let Registries {
        mut store,
        mut git,
        mut admin,
        ..
    } = Registries::new(hubdouble_api::register_all);
    let clock: Arc<dyn hubdouble_model::Clock> = Arc::new(ManualClock::new(Timestamp::SEED));
    git.clock(clock.clone());
    store.clock(clock.clone());
    let config = Arc::new(config);
    let store = store.build_with(config.clone());
    let hooks = hubdouble_hooks::Handle::start(store.clone(), clock.clone()).unwrap();
    let services = Arc::new(hubdouble_admin::Services {
        store: store.clone(),
        git: git.build(),
        hooks,
        clock: clock.clone(),
        config,
    });
    let github: Arc<dyn hubdouble_ext::GitHubCatalog> =
        Arc::new(hubdouble_ext::EmptyGitHubCatalog::default());
    let aikido_factory = hubdouble_ext_aikido::factory();
    let aikido_cfg = ExtConfig {
        name: hubdouble_ext_aikido::NAME,
        addr: "127.0.0.1:0".parse().unwrap(),
        base_url: "http://127.0.0.1:8001".to_owned(),
        seed: None,
        max_body_bytes: services.config.max_body_bytes,
    };
    let aikido_ext = aikido_factory
        .build(hubdouble_ext::ExtInit {
            config: aikido_cfg.clone(),
            clock: clock.clone(),
            env: &|_| None,
            github: Arc::clone(&github),
        })
        .unwrap();
    let aikido_mounted = Arc::new(hubdouble_ext::MountedExtension::new(
        aikido_ext,
        aikido_cfg,
        clock.clone(),
        Arc::clone(&github),
        None,
    ));
    let failing_ext: Arc<dyn Extension> = Arc::new(FailingSeedExt);
    let failing_info = failing_ext.info();
    let failing_mounted = Arc::new(hubdouble_ext::MountedExtension::new(
        failing_ext,
        ExtConfig {
            name: "failing",
            addr: "127.0.0.1:0".parse().unwrap(),
            base_url: "http://127.0.0.1:8099".to_owned(),
            seed: None,
            max_body_bytes: services.config.max_body_bytes,
        },
        clock,
        github,
        None,
    ));
    admin.mount_extensions(
        vec![aikido_factory.info(), failing_info],
        vec![Arc::clone(&aikido_mounted), failing_mounted],
    );

    // When loading the seed fails on the second extension
    let err = admin.load_seed(&services, &|_| None).unwrap_err();
    assert_eq!(err.status, 422);

    // Then both GitHub and the earlier Aikido extension rolled back cleanly
    let user_found = store
        .view(|tx| Ok(tx.table::<Accounts>().by_login("multi-ghost").is_some()))
        .unwrap();
    assert!(!user_found);
    let del_resp = aikido_mounted
        .handle_admin(
            Method::DELETE,
            &["code-repos".to_owned(), "55".to_owned()],
            hubdouble_ext::Query::default(),
            reqwest::header::HeaderMap::new(),
            bytes::Bytes::new(),
        )
        .await;
    assert_eq!(del_resp.status(), StatusCode::NOT_FOUND);
    services.hooks.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn aikido_reset_rejects_invalid_utf8_query_and_concurrent_reset_with_github_repo_lookup_does_not_deadlock()
 {
    // Given a seeded GitHub + Aikido server with an active token and an unseeded repo
    let server = seed_sync_server().await;
    let origin = server.extension_origin("aikido").unwrap().to_owned();
    let http = reqwest::Client::new();
    let token = mint_token(&http, &origin, "aikido-client", "top-secret-123").await;
    let unseeded = server
        .admin_ext(
            "aikido",
            Method::POST,
            "code-repos",
            Some(&json!({
                "name": "unseeded-before-bad-reset",
                "project": "octo-org",
                "url": "https://github.com/octo-org/unseeded-before-bad-reset"
            })),
        )
        .await;
    assert_eq!(unseeded.status, StatusCode::CREATED);
    let unseeded_id = unseeded.json()["id"].as_i64().unwrap();

    // When calling Aikido reset with non-UTF-8 percent-encoded query parameters
    for query in [
        "reset?revoke_tokens=%FF",
        "reset?revoke_tokens=%FF&revoke_tokens=true",
    ] {
        let resp = server.admin_ext("aikido", Method::POST, query, None).await;
        assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    // Then neither state reset nor token revocation occurred
    let check = http
        .get(format!("{origin}/api/public/v1/repositories/code"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(check.status(), StatusCode::OK);
    let repos: Vec<Value> = check.json().await.unwrap();
    assert!(repos.iter().any(|r| r["id"].as_i64() == Some(unseeded_id)));

    // When creating Aikido repos linked via github_repo concurrently with unified resets
    let create_loop = async {
        for i in 0..15 {
            let resp = server
                .admin_ext(
                    "aikido",
                    Method::POST,
                    "code-repos",
                    Some(&json!({
                        "github_repo": "octo-org/local-e2e",
                        "branch": format!("branch-{i}")
                    })),
                )
                .await;
            assert_eq!(resp.status, StatusCode::CREATED);
        }
    };
    let reset_loop = async {
        for _ in 0..15 {
            let resp = server.admin(Method::POST, "reset", None).await;
            assert_eq!(resp.status, StatusCode::NO_CONTENT);
        }
    };
    tokio::join!(create_loop, reset_loop);
}

#[derive(Clone, Default)]
struct PanickingCommitState {
    seeded: bool,
}

impl hubdouble_ext::ExtState for PanickingCommitState {
    fn restore_from(&mut self, seeded: &Self) {
        *self = seeded.clone();
    }
}

struct PanickingCommitExt {
    store: hubdouble_ext::ExtStore<PanickingCommitState>,
}

impl hubdouble_ext::Extension for PanickingCommitExt {
    fn info(&self) -> hubdouble_ext::ExtensionInfo {
        hubdouble_ext::ExtensionInfo {
            name: "panicking",
            description: "panics in commit_seed",
            default_port: 8097,
            seed_kinds: &["panicking_item"],
            operations: &[],
            expose_health_probes: false,
        }
    }

    fn load_seed(
        &self,
        _: Vec<hubdouble_ext::SeedEntry>,
        _: &hubdouble_ext::ExtSeedCtx<'_>,
    ) -> Result<(), hubdouble_ext::ExtError> {
        self.store
            .replace_and_snapshot(PanickingCommitState { seeded: true });
        Ok(())
    }

    fn commit_seed(&self) {
        panic!("simulated commit_seed panic");
    }

    fn rollback_seed(&self) {
        self.store.rollback_seed();
    }

    fn apply_admin_kind(
        &self,
        _: &str,
        _: Value,
        _: &hubdouble_ext::ExtSeedCtx<'_>,
    ) -> Result<Value, hubdouble_ext::ExtError> {
        Err(hubdouble_ext::ExtError::admin(
            hubdouble_model::ApiError::not_found(),
        ))
    }

    fn prepare_reset(&self) -> Result<hubdouble_ext::ResetCommit, hubdouble_ext::ExtError> {
        Ok(Box::new(|| {}))
    }

    fn handle(
        &self,
        _: hubdouble_ext::ExtRequest,
    ) -> hubdouble_ext::ExtFuture<hubdouble_ext::ExtReply> {
        let seeded = self
            .store
            .view(|s| Ok::<_, hubdouble_ext::ExtError>(s.seeded))
            .unwrap_or(false);
        Box::pin(async move {
            hubdouble_ext::ExtReply::json(StatusCode::OK, &json!({ "seeded": seeded }))
        })
    }

    fn handle_admin(
        &self,
        _: hubdouble_ext::ExtAdminRequest,
    ) -> hubdouble_ext::ExtFuture<hubdouble_ext::ExtAdminResponse> {
        Box::pin(async {
            hubdouble_ext::admin_error_response(&hubdouble_model::ApiError::not_found())
        })
    }
}

#[tokio::test]
async fn panicking_commit_seed_rolls_back_github_and_extension_state() {
    use std::sync::Arc;

    use hubdouble_admin::{Admin, Registrar, Services};
    use hubdouble_ext::{ExtConfig, ExtError, ExtStore, Extension};
    use hubdouble_git::GitBuilder;
    use hubdouble_model::{Config, ManualClock, Timestamp};
    use hubdouble_store::{Accounts, StoreBuilder};

    // Given a seed file with a GitHub user and an extension whose commit_seed panics
    let tmp = TempDir::new().unwrap();
    let seed_path = tmp.path().join("seed.yaml");
    std::fs::write(
        &seed_path,
        "- kind: user\n  login: rolled-back-on-commit-panic\n- kind: panicking_item\n  ok: true\n",
    )
    .unwrap();
    let clock: Arc<dyn hubdouble_model::Clock> = Arc::new(ManualClock::new(Timestamp::SEED));
    let mut store_builder = StoreBuilder::new();
    let mut rest = hubdouble_rest::Registry::new();
    let mut gql = hubdouble_gql::Registry::new();
    let mut git = GitBuilder::new(&mut store_builder);
    let mut admin = Admin::new();
    let mut r = Registrar {
        store: &mut store_builder,
        rest: &mut rest,
        gql: &mut gql,
        git: &mut git,
        admin: &mut admin,
    };
    hubdouble_api::register_all(&mut r);
    let config = Arc::new(Config {
        seed: Some(seed_path),
        ..Config::default()
    });
    let store = store_builder.build_with(Arc::clone(&config));
    let hooks = hubdouble_hooks::Handle::start_with(
        store.clone(),
        Arc::clone(&clock),
        hubdouble_hooks::Options::default(),
    )
    .unwrap();
    let services = Services {
        store: store.clone(),
        git: git.build(),
        hooks,
        clock: Arc::clone(&clock),
        config,
    };
    let ext = Arc::new(PanickingCommitExt {
        store: ExtStore::new(PanickingCommitState::default()),
    });
    let ext_ref = Arc::clone(&ext);
    let ext_trait: Arc<dyn Extension> = ext;
    let info = ext_trait.info();
    let mounted = Arc::new(hubdouble_ext::MountedExtension::new(
        ext_trait,
        ExtConfig {
            name: "panicking",
            addr: "127.0.0.1:0".parse().unwrap(),
            base_url: "http://127.0.0.1:8097".to_owned(),
            seed: None,
            max_body_bytes: 1024 * 1024,
        },
        clock,
        Arc::new(hubdouble_ext::EmptyGitHubCatalog::default()),
        None,
    ));
    admin.mount_extensions(vec![info], vec![mounted]);

    // When load_seed hits the panicking commit_seed finalizer
    let err = admin.load_seed(&services, &|_| None).unwrap_err();
    services.hooks.shutdown().await;

    // Then 500 is returned and both GitHub and extension state rolled back cleanly
    assert_eq!(err.status, 500);
    let user_present = store
        .view(|tx| {
            Ok(tx
                .table::<Accounts>()
                .by_login("rolled-back-on-commit-panic")
                .is_some())
        })
        .unwrap();
    assert!(!user_present);
    assert!(!ext_ref.store.view(|s| Ok::<_, ExtError>(s.seeded)).unwrap());
}
