use std::collections::BTreeMap;

use http::{Method, StatusCode};
use hubdouble_api_apps::{InstallationRequests, Manifests, Plans, Purchase, Purchases};
use hubdouble_hooks::AppHookConfigs;
use hubdouble_model::{Clock, Timestamp, Token, TokenKind};
use hubdouble_store::{Installations, Tokens};
use hubdouble_testkit::{Answer, Builder, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const JWT: &str = concat!(
    "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOjQwMDEsImlhdCI6MTc2NzIyNTU0MCwiZXhwIjoxNzY3MjI2MjAwfQ.",
    "Fb_Cv3LZFiOrzUD6Lno5Qf6-AANwusj3b1QaF1VaRQfOYIsKZGViN0GQFeGjdguShxI5K_LMgk1PIrCPCOSXqcP6-606bfAyxfZ4",
    "Fy4ud8oR6GLiB3fpnGL4Nek6rVcnFA-WgRgjJzEIocsWRjfeZysfk2Wk3xo4kd2-cy5p7KJIiTYxl9EGWz91jd-_rsRJ1ChtmRZx",
    "7D7uE6bxtphwoO8NfojSuCue9yrK1tyUwQFCeTH0FafdsF-TsWjQeC15nOdrhGU-QU9eYHge0Cd5v7Pke48VZcefC27B812TTExpB",
    "RAAlwwQvlUrAxc_ss-RjTXEqvhU2UZCKyYLpreDhA"
);
const OTHER_JWT: &str = concat!(
    "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOjQwMDIsImlhdCI6MTc2NzIyNTU0MCwiZXhwIjoxNzY3MjI2MjAwfQ.",
    "gobO4qnik78K0sFVCrmbD6FG02vW0XMALsekmCW_PF0t0GZsJUx0isvZDY84Zp54-2zB9ciCUTM48qfwPNVeTsO9B_8jFncvfp6",
    "f0uwi0SS8nQWyh7pZJs_7h_T2DlbIVHBjTTgXMtLvWpP5VIe9YjgYQp1TbepKztie1tg6DX61xly-vxhKH-nNZ6_D9zMFbgvEV",
    "GvNYzQl4KSX0BwtEHs-CFj_DunR-bAuDDaKKeKB2kC99uqfPNpWnlp03z1KYEiH3B7d9zj7nVMCE4RHf9NmXifV0Emikpkqsx2",
    "hWlO65sop7GoeCOQuKxK6QoYJjtCXQ14lIQyGZIpOOlEpDA"
);
const OTHER_APP_ID: i64 = 4002;
const FREE_PLAN_ID: i64 = 7001;
const PRO_PLAN_ID: i64 = 7002;
const OTHER_PLAN_ID: i64 = 7003;
const ALICE_USER_TOKEN: &str = "ghu_a11ce000000000000000000000000000000";
const CODE: &str = "c0de0000manifest";

fn builder() -> Builder {
    TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(json!({
            "kind": "app", "id": OTHER_APP_ID, "slug": "other-app", "owner": fixture::ALICE,
            "public_key": fixture::APP_PUBLIC_KEY
        }))
        .entry(
            json!({"kind": "org_membership", "org": fixture::SSO_ORG, "login": fixture::BOB,
                      "state": "active"}),
        )
}

fn app(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(JWT)
}

fn ok(answer: &Answer) -> Value {
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    answer.json()
}

async fn inject(server: &TestServer) {
    let answer = server
        .admin(
            Method::POST,
            "events",
            Some(
                &json!({"event": "github_app_authorization", "action": "revoked",
                         "app": fixture::APP_SLUG, "sender": fixture::ALICE}),
            ),
        )
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{:?}", answer.body);
}

#[tokio::test]
async fn an_app_that_sends_back_its_masked_secret_signs_its_next_delivery_with_the_mask() {
    // Given the fixture App, whose webhook signs with the fixture secret
    let server = builder().start().await;
    inject(&server).await;
    let first = server.deliveries_in_queue_order().await;
    assert!(first.last().unwrap().signed_with(fixture::WEBHOOK_SECRET));

    // When the App sends back the configuration that a read answers, with its masked secret,
    // and an event goes to the App
    let config = ok(&app(&server).get("app/hook/config").await);
    assert_eq!(config["secret"], "********");
    ok(&app(&server)
        .call_json(Method::PATCH, "app/hook/config", &config)
        .await);
    inject(&server).await;

    // Then the event is signed with the mask itself and not the earlier secret, as a hook
    // update was on live GitHub in the signature checks of krateo-blueprints/github-provider-kog
    // pull request 94
    let deliveries = server.deliveries_in_queue_order().await;
    let delivery = deliveries.last().unwrap();
    assert_eq!(delivery.json()["action"], "revoked");
    assert!(delivery.signed_with("********"));
    assert!(!delivery.signed_with(fixture::WEBHOOK_SECRET));
}

#[tokio::test]
async fn an_app_reads_and_changes_the_webhook_configuration_that_its_deliveries_use() {
    // Given the fixture App, whose webhook posts JSON to the receiver with the fixture secret
    let server = builder().start().await;

    // When the App reads its webhook configuration
    let config = ok(&app(&server).get("app/hook/config").await);

    // Then it holds the URL, the content type and SSL check, and hides the secret
    assert_eq!(config["url"], server.receiver.url());
    assert_eq!(config["content_type"], "json");
    assert_eq!(config["insecure_ssl"], "0");
    assert_eq!(config["secret"], "********");

    // When the App sets a new secret, the form content type and no SSL check
    let changed = ok(&app(&server)
        .call_json(
            Method::PATCH,
            "app/hook/config",
            &json!({"secret": "new-secret", "content_type": "form", "insecure_ssl": 1}),
        )
        .await);

    // Then the answer and a later read show the change, the secret still hidden
    assert_eq!(changed["content_type"], "form");
    assert_eq!(changed["insecure_ssl"], "1");
    assert_eq!(changed["secret"], "********");
    assert_eq!(changed["url"], server.receiver.url());
    assert_eq!(ok(&app(&server).get("app/hook/config").await), changed);

    // When an event goes to the App
    inject(&server).await;

    // Then it is signed with the new secret and sent as a form
    let deliveries = server.deliveries_in_queue_order().await;
    let delivery = deliveries.last().unwrap();
    assert!(delivery.signed_with("new-secret"));
    assert!(!delivery.signed_with(fixture::WEBHOOK_SECRET));

    // And the change of the active webhook sent a ping with the new configuration first
    let ping = &deliveries[deliveries.len() - 2];
    assert_eq!(ping.header("x-github-event"), "ping");
    assert!(ping.signed_with("new-secret"));
    assert_eq!(ping.json()["hook"]["config"]["content_type"], "form");
    assert_eq!(
        delivery.header("content-type"),
        "application/x-www-form-urlencoded"
    );
    assert_eq!(delivery.json()["action"], "revoked");

    // When the App moves its webhook to port 0, which no connection reaches, and an event goes
    // out
    let moved = "http://127.0.0.1:0/elsewhere";
    let answer = app(&server)
        .call_json(Method::PATCH, "app/hook/config", &json!({"url": moved}))
        .await;
    assert_eq!(ok(&answer)["url"], moved);
    let before = server.deliveries_in_queue_order().await.len();
    inject(&server).await;

    // Then the receiver gets nothing more, and the delivery log shows the failed attempt
    assert_eq!(server.deliveries_in_queue_order().await.len(), before);
    let log = ok(&app(&server).get("app/hook/deliveries").await);
    assert_eq!(log[0]["event"], "github_app_authorization");
    assert_ne!(log[0]["status_code"], 200);
}

#[tokio::test]
async fn a_content_type_change_of_an_active_webhook_sends_a_ping() {
    // Given the fixture App with its active webhook
    let server = builder().start().await;

    // When only its content type changes
    let changed = app(&server)
        .call_json(
            Method::PATCH,
            "app/hook/config",
            &json!({"content_type": "form"}),
        )
        .await;
    assert_eq!(ok(&changed)["content_type"], "form");

    // Then a ping with the new configuration arrives, sent as a form
    let deliveries = server.deliveries_in_queue_order().await;
    let ping = deliveries.last().unwrap();
    assert_eq!(ping.header("x-github-event"), "ping");
    assert_eq!(ping.json()["hook"]["config"]["content_type"], "form");
}

#[tokio::test]
async fn a_webhook_configuration_change_with_an_invalid_value_changes_nothing() {
    // Given the fixture App
    let server = builder().start().await;
    let before = ok(&app(&server).get("app/hook/config").await);

    for body in [
        json!({"url": "not a url"}),
        json!({"url": "ftp://example.com/hook"}),
        json!({"content_type": "xml"}),
        json!({"insecure_ssl": "2"}),
        json!({"insecure_ssl": true}),
    ] {
        // When the App sends the invalid value
        let answer = app(&server)
            .call_json(Method::PATCH, "app/hook/config", &body)
            .await;

        // Then it is refused and the configuration stays
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(ok(&app(&server).get("app/hook/config").await), before);
    }

    // When a user token reads the configuration
    let answer = GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .get("app/hook/config")
        .await;

    // Then only an App JWT passes
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_app_without_a_webhook_gets_one_through_the_configuration_inactive() {
    // Given an App without a webhook
    let server = builder().start().await;
    let other = GoGithub::new(&server).with_token(OTHER_JWT);

    // When it reads its configuration
    let config = ok(&other.get("app/hook/config").await);

    // Then it has no URL or secret
    assert_eq!(config, json!({"content_type": "json", "insecure_ssl": "0"}));

    // When it sets only a secret
    let config = ok(&other
        .call_json(Method::PATCH, "app/hook/config", &json!({"secret": "s"}))
        .await);

    // Then the configuration keeps it, still without a URL
    assert_eq!(config["secret"], "********");
    assert_eq!(config.get("url"), None);
    assert_eq!(ok(&other.get("app/hook/config").await), config);

    // When it then sets a URL
    let url = server.receiver.url().to_owned();
    let config = ok(&other
        .call_json(Method::PATCH, "app/hook/config", &json!({"url": url}))
        .await);

    // Then the configuration holds them, and no event goes out, as changing the configuration
    // does not activate a webhook
    assert_eq!(config["url"], url.as_str());
    assert_eq!(config["secret"], "********");
    assert_eq!(server.deliveries_in_queue_order().await.len(), 0);
}

fn manifest(code: &str, name: &str, owner: &str, hook: &str) -> Value {
    json!({
        "kind": "app_manifest", "code": code, "owner": owner,
        "manifest": {
            "name": name, "url": "https://example.com/octo",
            "description": "Made from a manifest",
            "hook_attributes": {"url": hook},
            "redirect_url": "https://example.com/redirect",
            "public": true,
            "default_events": ["issues", "push"],
            "default_permissions": {"issues": "write", "metadata": "read"}
        }
    })
}

async fn convert(server: &TestServer, code: &str) -> Answer {
    GoGithub::new(server)
        .call_json(
            Method::POST,
            &format!("app-manifests/{code}/conversions"),
            &json!({}),
        )
        .await
}

#[tokio::test]
async fn a_manifest_code_converts_once_into_an_app_with_its_secrets_and_key() {
    // Given a pending manifest of the org with its code
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .start()
        .await;
    let url = server.receiver.url().to_owned();
    let mut body = manifest(CODE, "Octo App", fixture::ORG, &url);
    body.as_object_mut().unwrap().remove("kind");
    let seeded = server
        .admin(Method::POST, "app_manifest", Some(&body))
        .await;
    assert_eq!(seeded.status, StatusCode::CREATED, "{:?}", seeded.body);

    // When the code is converted without credentials
    let answer = convert(&server, CODE).await;

    // Then the App is made from the manifest and the answer holds its secrets and key
    assert_eq!(answer.status, StatusCode::CREATED, "{:?}", answer.body);
    let made = answer.json();
    assert_eq!(made["slug"], "octo-app");
    assert_eq!(made["name"], "Octo App");
    assert_eq!(made["description"], "Made from a manifest");
    assert_eq!(made["external_url"], "https://example.com/octo");
    assert_eq!(made["owner"]["login"], fixture::ORG);
    assert_eq!(made["events"], json!(["issues", "push"]));
    assert_eq!(made["permissions"]["issues"], "write");
    assert_eq!(made["created_at"], "2026-01-01T00:00:00Z");
    let client_secret = made["client_secret"].as_str().unwrap();
    assert_eq!(client_secret.len(), 40);
    let webhook_secret = made["webhook_secret"].as_str().unwrap();
    assert_eq!(webhook_secret.len(), 40);
    assert!(made["client_id"].as_str().unwrap().starts_with("Iv"));
    let pem = made["pem"].as_str().unwrap();
    assert!(
        pem.starts_with("-----BEGIN RSA PRIVATE KEY-----\n"),
        "{pem}"
    );

    // And the App is public by its slug and sent a ping signed with its webhook secret
    let by_slug = ok(&GoGithub::new(&server).get("apps/octo-app").await);
    assert_eq!(by_slug["id"], made["id"]);
    let deliveries = server.deliveries_in_queue_order().await;
    let ping = deliveries.last().unwrap();
    assert_eq!(ping.header("x-github-event"), "ping");
    assert!(ping.signed_with(webhook_secret));
    assert_eq!(ping.json()["hook"]["app_id"], made["id"]);

    // When the code is converted again
    let again = convert(&server, CODE).await;

    // Then it is used up, as an unknown code
    assert_eq!(again.status, StatusCode::NOT_FOUND);
    assert_eq!(
        convert(&server, "unknown0").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_manifest_code_expires_after_an_hour() {
    // Given a pending manifest, and one made tomorrow
    let mut later = manifest(
        "tomorrow0",
        "Later App",
        fixture::ALICE,
        "https://example.com/hook",
    );
    later["created_at"] = json!("2026-01-02T00:00:00Z");
    let server = builder()
        .entry(manifest(
            CODE,
            "Octo App",
            fixture::ALICE,
            "https://example.com/hook",
        ))
        .entry(later)
        .start()
        .await;

    // Then a code from tomorrow does not convert yet
    assert_eq!(
        convert(&server, "tomorrow0").await.status,
        StatusCode::NOT_FOUND
    );

    // When an hour passes
    server.clock.advance(3600);

    // Then its code converts nothing
    assert_eq!(convert(&server, CODE).await.status, StatusCode::NOT_FOUND);
    let by_slug = GoGithub::new(&server).get("apps/octo-app").await;
    assert_eq!(by_slug.status, StatusCode::NOT_FOUND);

    // When a new manifest takes the expired code
    let mut again = manifest(CODE, "Octo App", fixture::ALICE, "https://example.com/hook");
    again.as_object_mut().unwrap().remove("kind");
    let seeded = server
        .admin(Method::POST, "app_manifest", Some(&again))
        .await;

    // Then the code works again for it
    assert_eq!(seeded.status, StatusCode::CREATED, "{:?}", seeded.body);
    assert_eq!(convert(&server, CODE).await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_code_used_again_by_a_new_manifest_makes_an_app_with_its_own_secrets() {
    // Given a converted manifest
    let server = builder()
        .entry(manifest(
            CODE,
            "Octo App",
            fixture::ALICE,
            "https://example.com/hook",
        ))
        .start()
        .await;
    let first = convert(&server, CODE).await.json();

    // When a new manifest comes with the same code and is converted
    let mut again = manifest(
        CODE,
        "Second App",
        fixture::ALICE,
        "https://example.com/hook",
    );
    again.as_object_mut().unwrap().remove("kind");
    let seeded = server
        .admin(Method::POST, "app_manifest", Some(&again))
        .await;
    assert_eq!(seeded.status, StatusCode::CREATED, "{:?}", seeded.body);
    let second = convert(&server, CODE).await;
    assert_eq!(second.status, StatusCode::CREATED);
    let second = second.json();

    // Then the second App shares no secret or key with the first
    for field in ["client_secret", "webhook_secret", "pem"] {
        assert_ne!(first[field], second[field], "{field}");
    }
}

#[tokio::test]
async fn a_manifest_whose_name_is_taken_does_not_convert() {
    // Given a manifest that names the fixture App's name
    let server = builder()
        .entry(manifest(
            CODE,
            "Fixture App",
            fixture::ALICE,
            "https://example.com/hook",
        ))
        .start()
        .await;

    // When its code is converted
    let answer = convert(&server, CODE).await;

    // Then the name is refused and the code stays
    assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    let left = server
        .server
        .services()
        .store
        .view(|tx| Ok(tx.table::<Manifests>().len()))
        .unwrap();
    assert_eq!(left, 1);

    for (code, name) in [
        ("namedbob", "Bob"),
        ("ghostly0", "Ghost"),
        ("toolong0", "An App Name That Has Thirty Five Ch"),
    ] {
        // When a manifest names another user's account, the ghost user's included, or has
        // more than 34 characters
        let mut body = manifest(code, name, fixture::ALICE, "https://example.com/hook");
        body.as_object_mut().unwrap().remove("kind");
        let seeded = server
            .admin(Method::POST, "app_manifest", Some(&body))
            .await;
        assert_eq!(seeded.status, StatusCode::CREATED, "{:?}", seeded.body);

        // Then the conversion refuses the name, as GitHub's registration rules do
        assert_eq!(
            convert(&server, code).await.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{name}"
        );
    }

    // When a manifest takes the name of its own owner
    let mut own = manifest(
        "ownname0",
        "Alice",
        fixture::ALICE,
        "https://example.com/hook",
    );
    own.as_object_mut().unwrap().remove("kind");
    let seeded = server.admin(Method::POST, "app_manifest", Some(&own)).await;
    assert_eq!(seeded.status, StatusCode::CREATED, "{:?}", seeded.body);

    // Then it converts
    assert_eq!(
        convert(&server, "ownname0").await.status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn the_same_seed_converts_a_manifest_into_the_same_app_on_two_servers() {
    // Given two fresh servers with the same pending manifest
    let mut made = Vec::new();
    for _ in 0..2 {
        let server = builder()
            .entry(manifest(
                CODE,
                "Octo App",
                fixture::ALICE,
                "https://example.com/hook",
            ))
            .start()
            .await;

        // When each converts the code
        let answer = convert(&server, CODE).await;
        assert_eq!(answer.status, StatusCode::CREATED);
        made.push(answer.json());
    }

    // Then both answer the same App, secrets and key
    for field in [
        "id",
        "node_id",
        "slug",
        "client_id",
        "client_secret",
        "webhook_secret",
        "pem",
        "created_at",
    ] {
        assert_eq!(made[0][field], made[1][field], "{field}");
    }
}

#[tokio::test]
async fn an_app_lists_the_pending_installation_requests_for_it() {
    // Given a request to install the App on the SSO org, where it is not installed, a request
    // for more access on the org, where it is, and a request for another App
    let server = builder()
        .entry(
            json!({"kind": "repository", "owner": fixture::SSO_ORG, "name": "shared",
                      "collaborators": [{"login": fixture::BOB, "permission": "write"}]}),
        )
        .entry(
            json!({"kind": "installation_request", "id": 8001, "app": fixture::APP_SLUG,
                      "account": fixture::SSO_ORG, "requester": fixture::BOB}),
        )
        .entry(
            json!({"kind": "installation_request", "id": 8002, "app": fixture::APP_SLUG,
                      "account": fixture::ORG, "requester": fixture::BOB}),
        )
        .entry(
            json!({"kind": "installation_request", "id": 8003, "app": OTHER_APP_ID,
                      "account": fixture::SSO_ORG, "requester": fixture::BOB}),
        )
        .start()
        .await;

    // When the App lists its installation requests
    let requests = ok(&app(&server).get("app/installation-requests").await);

    // Then both of its requests are pending, with the account and the requester
    assert_eq!(request_ids(&requests), [8001, 8002]);
    assert_eq!(requests[0]["account"]["login"], fixture::SSO_ORG);
    assert_eq!(requests[0]["requester"]["login"], fixture::BOB);
    assert_eq!(requests[0]["created_at"], "2026-01-01T00:00:00Z");
    assert!(requests[0]["node_id"].is_string());

    // When the App is installed on the SSO org
    let installed = server
        .admin(
            Method::POST,
            "installation",
            Some(&json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG})),
        )
        .await;
    assert_eq!(
        installed.status,
        StatusCode::CREATED,
        "{:?}",
        installed.body
    );

    // Then that request is fulfilled
    let requests = ok(&app(&server).get("app/installation-requests").await);
    assert_eq!(request_ids(&requests), [8002]);

    // When the org's installation is granted another repository, in the same second
    let granted = server
        .admin(
            Method::PATCH,
            &format!("installation/{}", fixture::INSTALLATION_ID),
            Some(&json!({"repositories": [fixture::PUBLIC_REPO, fixture::PRIVATE_REPO]})),
        )
        .await;
    assert_eq!(granted.status, StatusCode::OK, "{:?}", granted.body);

    // Then the request for more access is fulfilled too
    let requests = ok(&app(&server).get("app/installation-requests").await);
    assert_eq!(request_ids(&requests), Vec::<i64>::new());

    // When the access goes back to what it was
    let back = server
        .admin(
            Method::PATCH,
            &format!("installation/{}", fixture::INSTALLATION_ID),
            Some(&json!({"repositories": [fixture::PUBLIC_REPO]})),
        )
        .await;
    assert_eq!(back.status, StatusCode::OK, "{:?}", back.body);

    // Then the fulfilled request does not come back
    let requests = ok(&app(&server).get("app/installation-requests").await);
    assert_eq!(request_ids(&requests), Vec::<i64>::new());

    // When the other App lists its own
    let other = ok(&GoGithub::new(&server)
        .with_token(OTHER_JWT)
        .get("app/installation-requests?per_page=1")
        .await);

    // Then it sees only its request
    assert_eq!(other[0]["id"], 8003);
}

fn request_ids(requests: &Value) -> Vec<i64> {
    requests
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {requests}"))
        .iter()
        .filter_map(|r| r["id"].as_i64())
        .collect()
}

#[tokio::test]
async fn a_grant_of_one_repository_fulfils_only_the_request_for_it() {
    // Given the App installed on the org's public repository, and requests for the private
    // repository and for a third one
    let server = builder()
        .entry(json!({"kind": "repository", "owner": fixture::ORG, "name": "third"}))
        .start()
        .await;
    for repository in [fixture::PRIVATE_REPO, "third"] {
        let asked = server
            .admin(
                Method::POST,
                "installation_request",
                Some(&json!({"app": fixture::APP_SLUG, "account": fixture::ORG,
                             "requester": fixture::BOB, "repository": repository})),
            )
            .await;
        assert_eq!(asked.status, StatusCode::CREATED, "{:?}", asked.body);
    }

    // When the installation is granted the private repository
    let granted = server
        .admin(
            Method::PATCH,
            &format!("installation/{}", fixture::INSTALLATION_ID),
            Some(&json!({"repositories": [fixture::PUBLIC_REPO, fixture::PRIVATE_REPO]})),
        )
        .await;
    assert_eq!(granted.status, StatusCode::OK, "{:?}", granted.body);

    // Then only the request for the third repository stays pending
    let requests = ok(&app(&server).get("app/installation-requests").await);
    assert_eq!(request_ids(&requests).len(), 1);

    // When the third repository is deleted
    let gone = server
        .admin(
            Method::DELETE,
            &format!("repos/{}/third", fixture::ORG),
            None,
        )
        .await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT, "{:?}", gone.body);

    // Then its request goes with it
    let requests = ok(&app(&server).get("app/installation-requests").await);
    assert_eq!(request_ids(&requests), Vec::<i64>::new());
}

#[tokio::test]
async fn an_installation_on_another_repository_leaves_a_request_for_one_pending() {
    // Given a member's request for the App on one repository of the SSO org, where the App is
    // not installed
    let server = builder()
        .entry(json!({"kind": "repository", "owner": fixture::SSO_ORG, "name": "one"}))
        .entry(json!({"kind": "repository", "owner": fixture::SSO_ORG, "name": "two"}))
        .start()
        .await;
    let asked = server
        .admin(
            Method::POST,
            "installation_request",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "requester": fixture::BOB, "repository": "one"}),
            ),
        )
        .await;
    assert_eq!(asked.status, StatusCode::CREATED, "{:?}", asked.body);

    // When an owner installs the App on the other repository only
    let installed = server
        .admin(
            Method::POST,
            "installation",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "repositories": ["two"]}),
            ),
        )
        .await;
    assert_eq!(
        installed.status,
        StatusCode::CREATED,
        "{:?}",
        installed.body
    );

    // Then the request stays pending
    let requests = ok(&app(&server).get("app/installation-requests").await);
    assert_eq!(request_ids(&requests).len(), 1);

    // When a request names the repository the installation already has
    let covered = server
        .admin(
            Method::POST,
            "installation_request",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "requester": fixture::BOB, "repository": "two"}),
            ),
        )
        .await;

    // Then it is refused, as there is nothing to ask for
    assert_eq!(covered.status, StatusCode::UNPROCESSABLE_ENTITY);

    // When the installation is granted the requested repository
    let installation = ok(&app(&server).get("app/installations").await)
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["account"]["login"] == fixture::SSO_ORG)
        .map(|i| i["id"].clone())
        .unwrap();
    let granted = server
        .admin(
            Method::PATCH,
            &format!("installation/{installation}"),
            Some(&json!({"repositories": ["one", "two"]})),
        )
        .await;
    assert_eq!(granted.status, StatusCode::OK, "{:?}", granted.body);

    // Then the request is fulfilled
    let requests = ok(&app(&server).get("app/installation-requests").await);
    assert_eq!(request_ids(&requests), Vec::<i64>::new());
}

#[tokio::test]
async fn a_request_fulfilled_by_a_new_installation_stays_gone_after_a_narrowing() {
    // Given a member's request for one repository of the SSO org, where the App is not
    // installed
    let server = builder()
        .entry(json!({"kind": "repository", "owner": fixture::SSO_ORG, "name": "one"}))
        .entry(json!({"kind": "repository", "owner": fixture::SSO_ORG, "name": "two"}))
        .start()
        .await;
    let asked = server
        .admin(
            Method::POST,
            "installation_request",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "requester": fixture::BOB, "repository": "one"}),
            ),
        )
        .await;
    assert_eq!(asked.status, StatusCode::CREATED, "{:?}", asked.body);

    // When an owner installs the App on both repositories, then narrows it to the other one
    let installed = server
        .admin(
            Method::POST,
            "installation",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "repositories": ["one", "two"]}),
            ),
        )
        .await;
    assert_eq!(
        installed.status,
        StatusCode::CREATED,
        "{:?}",
        installed.body
    );
    let requests = ok(&app(&server).get("app/installation-requests").await);
    assert_eq!(request_ids(&requests), Vec::<i64>::new());
    let installation = ok(&app(&server).get("app/installations").await)
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["account"]["login"] == fixture::SSO_ORG)
        .map(|i| i["id"].clone())
        .unwrap();
    let narrowed = server
        .admin(
            Method::PATCH,
            &format!("installation/{installation}"),
            Some(&json!({"repositories": ["two"]})),
        )
        .await;
    assert_eq!(narrowed.status, StatusCode::OK, "{:?}", narrowed.body);

    // Then the fulfilled request does not come back
    let requests = ok(&app(&server).get("app/installation-requests").await);
    assert_eq!(request_ids(&requests), Vec::<i64>::new());
}

#[tokio::test]
async fn naming_the_implicit_metadata_permission_grants_nothing() {
    // Given the App installed on the SSO org with issue write access only, and a member's
    // request for more access
    let server = builder()
        .entry(json!({"kind": "installation", "app": fixture::APP_SLUG,
                      "account": fixture::SSO_ORG, "permissions": {"issues": "write"}}))
        .start()
        .await;
    let asked = server
        .admin(
            Method::POST,
            "installation_request",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "requester": fixture::BOB}),
            ),
        )
        .await;
    assert_eq!(asked.status, StatusCode::CREATED, "{:?}", asked.body);
    let installation = ok(&app(&server).get("app/installations").await)
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["account"]["login"] == fixture::SSO_ORG)
        .map(|i| i["id"].clone())
        .unwrap();

    // When the installation drops to issue read access and names metadata read, which every
    // installation holds
    let changed = server
        .admin(
            Method::PATCH,
            &format!("installation/{installation}"),
            Some(&json!({"permissions": {"issues": "read", "metadata": "read"}})),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);

    // Then the request stays pending
    let requests = ok(&app(&server).get("app/installation-requests").await);
    assert_eq!(request_ids(&requests).len(), 1);
}

#[tokio::test]
async fn naming_a_held_permission_by_its_other_name_grants_nothing() {
    // Given an App installed on the SSO org with keys read and issue write access, and a
    // member's request for more access
    let server = builder()
        .entry(
            json!({"kind": "app", "slug": "keyed-app", "owner": fixture::ALICE,
                      "public_key": fixture::APP_PUBLIC_KEY,
                      "permissions": {"keys": "read", "issues": "write"}}),
        )
        .entry(json!({"kind": "installation", "app": "keyed-app",
                      "account": fixture::SSO_ORG,
                      "permissions": {"keys": "read", "issues": "write"}}))
        .start()
        .await;
    let asked = server
        .admin(
            Method::POST,
            "installation_request",
            Some(&json!({"app": "keyed-app", "account": fixture::SSO_ORG,
                         "requester": fixture::BOB})),
        )
        .await;
    assert_eq!(asked.status, StatusCode::CREATED, "{:?}", asked.body);
    let installation = server
        .server
        .services()
        .store
        .view(|tx| {
            Ok(tx
                .table::<Installations>()
                .iter()
                .find(|i| i.account_id == fixture::SSO_ORG_ID)
                .map(|i| i.id))
        })
        .unwrap()
        .unwrap();

    // When the installation drops to issue read access and names keys by its other name
    let changed = server
        .admin(
            Method::PATCH,
            &format!("installation/{installation}"),
            Some(&json!({"permissions": {"git_ssh_keys": "read", "issues": "read"}})),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);

    // Then the request stays
    let left = server
        .server
        .services()
        .store
        .view(|tx| Ok(tx.table::<InstallationRequests>().len()))
        .unwrap();
    assert_eq!(left, 1);
}

#[tokio::test]
async fn narrowing_an_installation_of_all_repositories_fulfils_no_request() {
    // Given the App installed on every repository of the SSO org and a member's request for
    // more access
    let server = builder()
        .entry(json!({"kind": "installation", "app": fixture::APP_SLUG,
                      "account": fixture::SSO_ORG, "repository_selection": "all"}))
        .entry(json!({"kind": "repository", "owner": fixture::SSO_ORG, "name": "one"}))
        .start()
        .await;
    let asked = server
        .admin(
            Method::POST,
            "installation_request",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "requester": fixture::BOB}),
            ),
        )
        .await;
    assert_eq!(asked.status, StatusCode::CREATED, "{:?}", asked.body);
    let installation = ok(&app(&server).get("app/installations").await)
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["account"]["login"] == fixture::SSO_ORG)
        .map(|i| i["id"].clone())
        .unwrap();

    // When the installation is narrowed to one repository
    let narrowed = server
        .admin(
            Method::PATCH,
            &format!("installation/{installation}"),
            Some(&json!({"repository_selection": "selected", "repositories": ["one"]})),
        )
        .await;
    assert_eq!(narrowed.status, StatusCode::OK, "{:?}", narrowed.body);

    // Then the request stays pending, as a narrowing grants nothing
    let requests = ok(&app(&server).get("app/installation-requests").await);
    assert_eq!(request_ids(&requests).len(), 1);
}

#[tokio::test]
async fn a_seeded_scheduled_change_follows_the_seat_rules_of_its_plan() {
    // Given the listing
    let server = market().start().await;

    for pending in [
        json!({"plan": OTHER_PLAN_ID}),
        json!({"plan": OTHER_PLAN_ID, "unit_count": 0}),
    ] {
        // When a purchase of the other App's per-seat plan is seeded with a change to that plan
        // without a seat count
        let answer = server
            .admin(
                Method::POST,
                "marketplace_purchase",
                Some(&json!({"app": "other-app", "account": fixture::SSO_ORG,
                             "plan": OTHER_PLAN_ID, "unit_count": 1,
                             "pending": pending})),
            )
            .await;

        // Then it is refused, as the admin change would refuse it
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{pending}");
    }

    // When a purchase is seeded with a change to a flat plan that names seats
    let flat = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "plan": FREE_PLAN_ID,
                         "pending": {"plan": PRO_PLAN_ID, "unit_count": 5}}),
            ),
        )
        .await;
    assert_eq!(flat.status, StatusCode::CREATED, "{:?}", flat.body);

    // Then the change holds no seats, as a flat plan has none
    let read = ok(&app(&server)
        .get(&format!(
            "marketplace_listing/accounts/{}",
            fixture::SSO_ORG_ID
        ))
        .await);
    assert_eq!(
        read["marketplace_pending_change"]["plan"]["id"],
        PRO_PLAN_ID
    );
    assert_eq!(
        read["marketplace_pending_change"]["unit_count"],
        Value::Null
    );
}

#[tokio::test]
async fn a_request_for_more_access_outlives_an_uninstall_and_needs_a_member() {
    // Given the App installed on the org and a member's request for more access
    let server = builder().start().await;
    let more = server
        .admin(
            Method::POST,
            "installation_request",
            Some(&json!({"app": fixture::APP_SLUG, "account": fixture::ORG,
                         "requester": fixture::BOB})),
        )
        .await;
    assert_eq!(more.status, StatusCode::CREATED, "{:?}", more.body);

    // When a repository of the installation is deleted, which no owner granted
    server.clock.advance(60);
    let gone = server
        .admin(
            Method::DELETE,
            &format!("repos/{}/{}", fixture::ORG, fixture::PUBLIC_REPO),
            None,
        )
        .await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT, "{:?}", gone.body);

    // Then the request stays pending
    let requests = ok(&app(&server).get("app/installation-requests").await);
    assert_eq!(request_ids(&requests).len(), 1);

    // When the installation is deleted
    let deleted = server
        .admin(
            Method::DELETE,
            &format!("installation/{}", fixture::INSTALLATION_ID),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);

    // Then the request stays pending, as nothing granted it
    let requests = ok(&app(&server).get("app/installation-requests").await);
    assert_eq!(request_ids(&requests).len(), 1);

    // When a request names a requester who is neither a member nor a collaborator of the
    // organization
    let outsider = server
        .admin(
            Method::POST,
            "installation_request",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "requester": fixture::CAROL}),
            ),
        )
        .await;

    // Then it is refused, as only a member or an outside collaborator asks the owner
    assert_eq!(outsider.status, StatusCode::UNPROCESSABLE_ENTITY);

    // When an owner of the organization is named as the requester
    let owner = server
        .admin(
            Method::POST,
            "installation_request",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "requester": fixture::ALICE}),
            ),
        )
        .await;

    // Then it is refused, as GitHub's install docs send a request only for a member or an
    // outside collaborator who cannot install the App, and an owner can
    assert_eq!(owner.status, StatusCode::UNPROCESSABLE_ENTITY);

    // When an outside collaborator on one of the organization's repositories asks
    let collaborator = server
        .admin(
            Method::POST,
            "installation_request",
            Some(&json!({"app": OTHER_APP_ID, "account": fixture::ORG,
                         "requester": fixture::CAROL})),
        )
        .await;

    // Then the request is taken
    assert_eq!(
        collaborator.status,
        StatusCode::CREATED,
        "{:?}",
        collaborator.body
    );
}

fn market() -> Builder {
    builder()
        .entry(
            json!({"kind": "marketplace_plan", "id": FREE_PLAN_ID, "app": fixture::APP_SLUG,
                      "name": "Free", "description": "Try it", "price_model": "FREE"}),
        )
        .entry(
            json!({"kind": "marketplace_plan", "id": PRO_PLAN_ID, "app": fixture::APP_SLUG,
                      "name": "Pro", "description": "All of it", "price_model": "FLAT_RATE",
                      "monthly_price_in_cents": 1099, "yearly_price_in_cents": 11870,
                      "has_free_trial": true, "bullets": ["Fast", "Kind"]}),
        )
        .entry(
            json!({"kind": "marketplace_plan", "id": OTHER_PLAN_ID, "app": "other-app",
                      "name": "Seat", "price_model": "PER_UNIT", "unit_name": "seat",
                      "monthly_price_in_cents": 100}),
        )
        .entry(
            json!({"kind": "marketplace_purchase", "app": fixture::APP_SLUG,
                      "account": fixture::ORG, "plan": PRO_PLAN_ID,
                      "next_billing_date": "2026-02-01T00:00:00Z"}),
        )
        .entry(
            json!({"kind": "marketplace_purchase", "app": fixture::APP_SLUG,
                      "account": fixture::ALICE, "plan": FREE_PLAN_ID}),
        )
        .entry(
            json!({"kind": "marketplace_purchase", "app": fixture::APP_SLUG,
                      "account": fixture::BOB, "plan": PRO_PLAN_ID, "billing_cycle": "yearly"}),
        )
        .entry(json!({"kind": "marketplace_purchase", "app": "other-app",
                      "account": fixture::CAROL, "plan": OTHER_PLAN_ID, "unit_count": 3}))
}

#[tokio::test]
async fn an_app_reads_the_plans_and_purchases_of_its_marketplace_listing() {
    // Given the App's listing with a free and a paid plan, and purchases of both
    let server = market().start().await;

    // When the App lists its plans
    let plans = ok(&app(&server).get("marketplace_listing/plans").await);

    // Then it sees its own plans, numbered in order
    assert_eq!(plans.as_array().map(Vec::len), Some(2));
    assert_eq!(plans[0]["id"], FREE_PLAN_ID);
    assert_eq!(plans[0]["number"], 1);
    assert_eq!(plans[0]["price_model"], "FREE");
    assert_eq!(plans[1]["number"], 2);
    assert_eq!(plans[1]["monthly_price_in_cents"], 1099);
    assert_eq!(plans[1]["bullets"], json!(["Fast", "Kind"]));
    assert_eq!(plans[1]["state"], "published");
    assert!(
        plans[1]["accounts_url"]
            .as_str()
            .unwrap()
            .ends_with(&format!(
                "/marketplace_listing/plans/{PRO_PLAN_ID}/accounts"
            ))
    );

    // When it lists the accounts on the paid plan, oldest first
    let path = format!("marketplace_listing/plans/{PRO_PLAN_ID}/accounts");
    let oldest = ok(&app(&server)
        .get(&format!("{path}?sort=created&direction=asc"))
        .await);

    // Then each account shows its purchase and whether the App is installed on it
    let logins: Vec<&str> = oldest
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["login"].as_str().unwrap())
        .collect();
    assert_eq!(logins, [fixture::ORG, fixture::BOB]);
    assert_eq!(oldest[0]["type"], "Organization");
    assert_eq!(oldest[0]["marketplace_purchase"]["is_installed"], true);
    assert_eq!(oldest[0]["marketplace_purchase"]["plan"]["id"], PRO_PLAN_ID);
    assert_eq!(
        oldest[0]["marketplace_purchase"]["next_billing_date"],
        "2026-02-01T00:00:00Z"
    );
    assert_eq!(oldest[0]["marketplace_pending_change"], Value::Null);
    assert_eq!(oldest[1]["type"], "User");
    assert_eq!(oldest[1]["marketplace_purchase"]["billing_cycle"], "yearly");
    assert_eq!(oldest[1]["marketplace_purchase"]["is_installed"], false);

    // When it lists them without a direction
    let newest = ok(&app(&server).get(&path).await);

    // Then the newest comes first
    assert_eq!(newest[0]["login"], fixture::BOB);

    // When it reads one account's purchase
    let alice = ok(&app(&server)
        .get(&format!(
            "marketplace_listing/accounts/{}",
            fixture::ALICE_ID
        ))
        .await);

    // Then it shows the free plan
    assert_eq!(alice["login"], fixture::ALICE);
    assert_eq!(alice["marketplace_purchase"]["plan"]["name"], "Free");
}

#[tokio::test]
async fn a_marketplace_read_outside_the_apps_listing_finds_nothing() {
    // Given two Apps, each with its own plan and purchases
    let server = market().start().await;

    // When the App reads the other App's plan and an account that bought only from the other
    let plan = app(&server)
        .get(&format!(
            "marketplace_listing/plans/{OTHER_PLAN_ID}/accounts"
        ))
        .await;
    let carol = app(&server)
        .get(&format!(
            "marketplace_listing/accounts/{}",
            fixture::CAROL_ID
        ))
        .await;

    // Then neither is found
    assert_eq!(plan.status, StatusCode::NOT_FOUND);
    assert_eq!(carol.status, StatusCode::NOT_FOUND);

    // When the sort or the direction is not one GitHub knows
    for query in ["sort=price", "sort=created&direction=up"] {
        let answer = app(&server)
            .get(&format!(
                "marketplace_listing/plans/{PRO_PLAN_ID}/accounts?{query}"
            ))
            .await;

        // Then the list is refused
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
    }

    // When a direction comes without a sort
    let answer = app(&server)
        .get(&format!(
            "marketplace_listing/plans/{PRO_PLAN_ID}/accounts?direction=sideways"
        ))
        .await;

    // Then it is ignored, as the description says
    assert_eq!(answer.status, StatusCode::OK);

    // When a user token lists plans
    let answer = GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .get("marketplace_listing/plans")
        .await;

    // Then only an App JWT passes
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
}

fn user_token(server: &TestServer, value: &str, app_id: i64, user_id: i64) -> GoGithub {
    let now = server.clock.now();
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: value.to_owned(),
                kind: TokenKind::User,
                app_id: Some(app_id),
                installation_id: None,
                user_id: Some(user_id),
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: Vec::new(),
                expires_at: Some(now.plus_seconds(8 * 3600)),
                revoked: false,
                owner_seeded: false,
                created_at: now,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("add the token {value}: {e:?}"));
    GoGithub::new(server).with_token(value)
}

#[tokio::test]
async fn a_user_lists_the_purchases_of_the_app_for_their_accounts() {
    // Given purchases on alice's account and on the org she owns, and alice's user token of
    // the App
    let server = market().start().await;
    let alice = user_token(
        &server,
        ALICE_USER_TOKEN,
        fixture::APP_ID,
        fixture::ALICE_ID,
    );

    // When she lists her subscriptions
    let mine = ok(&alice.get("user/marketplace_purchases").await);

    // Then she sees both, with the account and the plan
    let logins: Vec<&str> = mine
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["account"]["login"].as_str().unwrap())
        .collect();
    assert_eq!(logins, [fixture::ORG, fixture::ALICE]);
    assert_eq!(mine[1]["plan"]["id"], FREE_PLAN_ID);
    assert_eq!(mine[0]["account"]["type"], "Organization");
    assert_eq!(mine[0]["billing_cycle"], "monthly");

    // When bob, who does not administer the SSO org, orders a plan for it
    let ordered = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "plan": FREE_PLAN_ID, "sender": fixture::BOB}),
            ),
        )
        .await;
    assert_eq!(ordered.status, StatusCode::CREATED, "{:?}", ordered.body);
    let bob = user_token(
        &server,
        "ghu_b0b00000000000000000000000000000000",
        fixture::APP_ID,
        fixture::BOB_ID,
    );

    // Then his subscriptions show the order he made, beside his own purchase
    let his = ok(&bob.get("user/marketplace_purchases").await);
    let logins: Vec<&str> = his
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["account"]["login"].as_str().unwrap())
        .collect();
    assert_eq!(logins, [fixture::BOB, fixture::SSO_ORG]);

    // When she lists them with her personal token, which no App issued
    let personal = ok(&GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .get("user/marketplace_purchases")
        .await);

    // Then there is nothing to list, as live GitHub answers an OAuth App's token
    assert_eq!(personal, json!([]));

    // When she lists them with a user token scoped to the org's installation
    let now = server.clock.now();
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: "ghu_5c0bed00000000000000000000000000000".to_owned(),
                kind: TokenKind::User,
                app_id: Some(fixture::APP_ID),
                installation_id: Some(fixture::INSTALLATION_ID),
                user_id: Some(fixture::ALICE_ID),
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: Vec::new(),
                expires_at: Some(now.plus_seconds(8 * 3600)),
                revoked: false,
                owner_seeded: false,
                created_at: now,
            })?;
            Ok(())
        })
        .unwrap();
    let scoped = ok(&GoGithub::new(&server)
        .with_token("ghu_5c0bed00000000000000000000000000000")
        .get("user/marketplace_purchases")
        .await);

    // Then only the org's purchase is listed, as the token is scoped to it
    assert_eq!(scoped.as_array().map(Vec::len), Some(1));
    assert_eq!(scoped[0]["account"]["login"], fixture::ORG);
}

#[tokio::test]
async fn an_app_without_a_listing_or_with_a_draft_plan_sells_nothing() {
    // Given an App whose listing has only a draft plan, and one with no listing
    let server = builder()
        .entry(
            json!({"kind": "marketplace_plan", "id": FREE_PLAN_ID, "app": "other-app",
                      "name": "Soon", "price_model": "FREE", "state": "draft"}),
        )
        .start()
        .await;

    // When the App without a listing lists its plans
    let answer = app(&server).get("marketplace_listing/plans").await;

    // Then there is no listing to find
    assert_eq!(answer.status, StatusCode::NOT_FOUND);

    // When an account buys the draft plan
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": "other-app", "account": fixture::BOB, "plan": FREE_PLAN_ID})),
        )
        .await;

    // Then the purchase is refused, as only a published plan can be bought
    assert_eq!(bought.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_bill_after_a_short_month_comes_back_to_the_purchase_day() {
    // Given the SSO org's monthly paid purchase made on January 31, billed first on February 28
    let server = market().start().await;
    server.clock.advance(30 * 86_400);
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "plan": PRO_PLAN_ID}),
            ),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // When a change is applied after that bill
    server.clock.advance(29 * 86_400);
    let carol = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::SSO_ORG
    );
    let changed = server
        .admin(
            Method::PATCH,
            &carol,
            Some(&json!({"billing_cycle": "monthly"})),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);

    // Then the first bill fell on February 28 and the next one on March 31, the purchase day
    let events = purchase_events(&server).await;
    assert_eq!(
        events[0]["marketplace_purchase"]["next_billing_date"],
        "2026-02-28T00:00:00Z"
    );
    assert_eq!(
        events[1]["marketplace_purchase"]["next_billing_date"],
        "2026-03-31T00:00:00Z"
    );
}

#[tokio::test]
async fn a_first_paid_plan_starts_billing_on_the_day_of_the_upgrade() {
    // Given the SSO org on the free plan since January 1, its only purchase
    let server = market().start().await;
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "plan": FREE_PLAN_ID}),
            ),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // When it moves to the paid plan on January 10
    server.clock.advance(9 * 86_400);
    let org = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::SSO_ORG
    );
    let changed = server
        .admin(Method::PATCH, &org, Some(&json!({"plan": PRO_PLAN_ID})))
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);

    // Then its billing cycle starts with that first paid purchase
    let events = purchase_events(&server).await;
    assert_eq!(
        events[1]["marketplace_purchase"]["next_billing_date"],
        "2026-02-10T00:00:00Z"
    );
}

#[tokio::test]
async fn a_bill_after_a_trial_keeps_the_day_the_trial_ended() {
    // Given the SSO org's trial of the paid plan, which ends and is first billed on January
    // 15, on an account that pays for nothing else
    let server = market().start().await;
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "plan": PRO_PLAN_ID, "on_free_trial": true}),
            ),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // When a change is applied after that first bill
    server.clock.advance(19 * 86_400);
    let carol = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::SSO_ORG
    );
    let changed = server
        .admin(
            Method::PATCH,
            &carol,
            Some(&json!({"on_free_trial": false})),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);

    // Then the next bill is one cycle after the trial's end, not on the purchase day
    let events = purchase_events(&server).await;
    assert_eq!(
        events[1]["marketplace_purchase"]["next_billing_date"],
        "2026-02-15T00:00:00Z"
    );
}

#[tokio::test]
async fn a_trial_on_an_account_that_pays_already_renews_on_its_billing_day() {
    // Given carol, who pays for the other App on the first of each month, on a trial of the
    // paid plan that ends on January 15
    let server = market().start().await;
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": fixture::APP_SLUG, "account": fixture::CAROL,
                         "plan": PRO_PLAN_ID, "on_free_trial": true})),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // When the trial converts after it ended
    server.clock.advance(19 * 86_400);
    let carol = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::CAROL
    );
    let changed = server
        .admin(
            Method::PATCH,
            &carol,
            Some(&json!({"on_free_trial": false})),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);

    // Then the first bill was the trial's end and the next falls on the account's billing day
    let events = purchase_events(&server).await;
    assert_eq!(
        events[0]["marketplace_purchase"]["next_billing_date"],
        "2026-01-15T00:00:00Z"
    );
    assert_eq!(
        events[1]["marketplace_purchase"]["next_billing_date"],
        "2026-02-01T00:00:00Z"
    );
}

#[tokio::test]
async fn a_billing_day_on_the_31st_survives_two_short_months() {
    // Given the SSO org's trial from January 17 that ends and is first billed on January 31,
    // on an account that pays for nothing else
    let server = market().start().await;
    server.clock.advance(16 * 86_400);
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "plan": PRO_PLAN_ID, "on_free_trial": true,
                         "free_trial_ends_on": "2026-01-31T00:00:00Z"}),
            ),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);
    let carol = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::SSO_ORG
    );

    // When a change comes after the January bill, and another after the February one
    for days in [15, 28] {
        server.clock.advance(days * 86_400);
        let changed = server
            .admin(
                Method::PATCH,
                &carol,
                Some(&json!({"on_free_trial": false})),
            )
            .await;
        assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);
    }

    // Then the bills fall on February 28 and then March 31, the trial's end day
    let events = purchase_events(&server).await;
    assert_eq!(
        events[1]["marketplace_purchase"]["next_billing_date"],
        "2026-02-28T00:00:00Z"
    );
    assert_eq!(
        events[2]["marketplace_purchase"]["next_billing_date"],
        "2026-03-31T00:00:00Z"
    );
}

#[tokio::test]
async fn a_change_at_once_from_a_trial_to_a_plan_without_one_ends_the_trial() {
    // Given carol on a trial of the paid plan
    let server = market().start().await;
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": fixture::APP_SLUG, "account": fixture::CAROL,
                         "plan": PRO_PLAN_ID, "on_free_trial": true})),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // When she moves at once to the free plan, which has no trial
    let carol = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::CAROL
    );
    let changed = server
        .admin(Method::PATCH, &carol, Some(&json!({"plan": FREE_PLAN_ID})))
        .await;

    // Then the change applies and her trial ends, as a scheduled change does
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);
    let read = ok(&app(&server)
        .get(&format!(
            "marketplace_listing/accounts/{}",
            fixture::CAROL_ID
        ))
        .await);
    assert_eq!(read["marketplace_purchase"]["on_free_trial"], false);
}

fn purchase_of(server: &TestServer, account_id: i64) -> Purchase {
    server
        .server
        .services()
        .store
        .view(|tx| {
            Ok(tx
                .table::<Purchases>()
                .referring(account_id)
                .last()
                .map(|p| Purchase::clone(p)))
        })
        .unwrap_or_else(|e| panic!("read the purchase: {e:?}"))
        .unwrap_or_else(|| panic!("no purchase of {account_id}"))
}

#[tokio::test]
async fn a_second_paid_purchase_bills_on_the_accounts_billing_day() {
    // Given the org's paid purchase, billed on the first of each month
    let server = market().start().await;

    // When the org buys a paid plan of the other App on January 20
    server.clock.advance(19 * 86_400);
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": "other-app", "account": fixture::ORG,
                         "plan": OTHER_PLAN_ID, "unit_count": 2})),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // Then it is first billed on the account's billing day, February 1
    let purchase = purchase_of(&server, fixture::ORG_ID);
    assert_eq!(purchase.app_id, OTHER_APP_ID);
    assert_eq!(
        purchase.next_billing_date,
        Timestamp::parse("2026-02-01T00:00:00Z").ok()
    );
}

#[tokio::test]
async fn a_second_yearly_purchase_renews_on_the_accounts_yearly_date() {
    // Given bob's yearly paid purchase of January 1, renewing on January 1, 2027
    let server = market().start().await;

    // When he buys a yearly paid plan of the other App on February 15
    server.clock.advance(45 * 86_400);
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": "other-app", "account": fixture::BOB,
                         "plan": OTHER_PLAN_ID, "unit_count": 1,
                         "billing_cycle": "yearly"})),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // Then it renews with the first on the account's yearly date
    let purchase = purchase_of(&server, fixture::BOB_ID);
    assert_eq!(purchase.app_id, OTHER_APP_ID);
    assert_eq!(
        purchase.next_billing_date,
        Timestamp::parse("2027-01-01T00:00:00Z").ok()
    );
}

#[tokio::test]
async fn a_yearly_purchase_renews_on_the_yearly_date_of_an_account_that_also_pays_monthly() {
    // Given the org paying monthly since January 1 and yearly for the other App, renewing on
    // January 1, 2027, and a third App with a paid plan
    let server = market()
        .entry(json!({"kind": "marketplace_purchase", "app": "other-app",
                      "account": fixture::ORG, "plan": OTHER_PLAN_ID, "unit_count": 1,
                      "billing_cycle": "yearly", "next_billing_date": "2027-01-01T00:00:00Z"}))
        .entry(
            json!({"kind": "app", "slug": "third-app", "owner": fixture::ALICE,
                      "public_key": fixture::APP_PUBLIC_KEY}),
        )
        .entry(
            json!({"kind": "marketplace_plan", "id": 7005, "app": "third-app",
                      "name": "Plus", "price_model": "FLAT_RATE",
                      "monthly_price_in_cents": 500, "yearly_price_in_cents": 5000}),
        )
        .start()
        .await;

    // When the org buys the third App's plan yearly on January 20
    server.clock.advance(19 * 86_400);
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": "third-app", "account": fixture::ORG, "plan": 7005,
                         "billing_cycle": "yearly"}),
            ),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // Then it renews with the other yearly purchase, not on the monthly date
    let purchase = purchase_of(&server, fixture::ORG_ID);
    assert_eq!(
        purchase.next_billing_date,
        Timestamp::parse("2027-01-01T00:00:00Z").ok()
    );
}

#[tokio::test]
async fn a_yearly_purchase_on_an_account_that_pays_monthly_renews_a_year_on() {
    // Given the org's monthly paid purchase, billed on the first of each month
    let server = market().start().await;

    // When the org buys a yearly paid plan of the other App on January 20
    server.clock.advance(19 * 86_400);
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": "other-app", "account": fixture::ORG,
                         "plan": OTHER_PLAN_ID, "unit_count": 1,
                         "billing_cycle": "yearly"})),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // Then it renews on the account's billing day a year on, not within the month
    let purchase = purchase_of(&server, fixture::ORG_ID);
    assert_eq!(purchase.app_id, OTHER_APP_ID);
    assert_eq!(
        purchase.next_billing_date,
        Timestamp::parse("2027-01-01T00:00:00Z").ok()
    );
}

#[tokio::test]
async fn a_yearly_purchase_before_the_monthly_billing_day_renews_a_year_on() {
    // Given the SSO org paying monthly, billed on the 25th
    let server = market()
        .entry(
            json!({"kind": "marketplace_purchase", "app": fixture::APP_SLUG,
                      "account": fixture::SSO_ORG, "plan": PRO_PLAN_ID,
                      "next_billing_date": "2026-01-25T00:00:00Z"}),
        )
        .start()
        .await;

    // When it buys a yearly paid plan of the other App on January 20
    server.clock.advance(19 * 86_400);
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": "other-app", "account": fixture::SSO_ORG,
                         "plan": OTHER_PLAN_ID, "unit_count": 1,
                         "billing_cycle": "yearly"})),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // Then it renews on the 25th a year on, not five days later
    let purchase = purchase_of(&server, fixture::SSO_ORG_ID);
    assert_eq!(purchase.app_id, OTHER_APP_ID);
    assert_eq!(
        purchase.next_billing_date,
        Timestamp::parse("2027-01-25T00:00:00Z").ok()
    );
}

#[tokio::test]
async fn a_yearly_trial_converted_late_on_a_monthly_account_renews_a_year_on() {
    // Given the SSO org paying monthly on the 25th, on a yearly trial of the other App that
    // ends on January 15
    let server = market()
        .entry(
            json!({"kind": "marketplace_purchase", "app": fixture::APP_SLUG,
                      "account": fixture::SSO_ORG, "plan": PRO_PLAN_ID,
                      "next_billing_date": "2026-01-25T00:00:00Z"}),
        )
        .entry(
            json!({"kind": "marketplace_plan", "id": 7004, "app": "other-app",
                      "name": "Team", "price_model": "FLAT_RATE",
                      "monthly_price_in_cents": 500, "has_free_trial": true}),
        )
        .start()
        .await;
    let trial = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": "other-app", "account": fixture::SSO_ORG, "plan": 7004,
                         "billing_cycle": "yearly", "on_free_trial": true}),
            ),
        )
        .await;
    assert_eq!(trial.status, StatusCode::CREATED, "{:?}", trial.body);

    // When the trial converts on January 20, after it ended
    server.clock.advance(19 * 86_400);
    let path = format!("marketplace_purchase/other-app/{}", fixture::SSO_ORG);
    let changed = server
        .admin(Method::PATCH, &path, Some(&json!({"on_free_trial": false})))
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);

    // Then it renews on the 25th a year on, not within the month
    let purchase = purchase_of(&server, fixture::SSO_ORG_ID);
    assert_eq!(purchase.app_id, OTHER_APP_ID);
    assert_eq!(
        purchase.next_billing_date,
        Timestamp::parse("2027-01-25T00:00:00Z").ok()
    );
}

#[tokio::test]
async fn a_trial_converted_onto_the_accounts_date_keeps_that_day_afterwards() {
    // Given the SSO org on a monthly trial of the paid plan from January 1 to 15, and paying
    // monthly for the other App from January 5
    let server = market().start().await;
    let trial = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "plan": PRO_PLAN_ID, "on_free_trial": true}),
            ),
        )
        .await;
    assert_eq!(trial.status, StatusCode::CREATED, "{:?}", trial.body);
    server.clock.advance(4 * 86_400);
    let paid = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": "other-app", "account": fixture::SSO_ORG,
                         "plan": OTHER_PLAN_ID, "unit_count": 1})),
        )
        .await;
    assert_eq!(paid.status, StatusCode::CREATED, "{:?}", paid.body);
    let path = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::SSO_ORG
    );

    // When the trial converts on January 20 and a downgrade is scheduled on February 10
    server.clock.advance(15 * 86_400);
    let converted = server
        .admin(Method::PATCH, &path, Some(&json!({"on_free_trial": false})))
        .await;
    assert_eq!(converted.status, StatusCode::OK, "{:?}", converted.body);
    server.clock.advance(21 * 86_400);
    let scheduled = server
        .admin(
            Method::PATCH,
            &path,
            Some(&json!({"plan": FREE_PLAN_ID, "pending": true})),
        )
        .await;
    assert_eq!(scheduled.status, StatusCode::OK, "{:?}", scheduled.body);

    // Then the downgrade comes on the account's day, March 5, not on the trial's 15th
    let pending = server
        .server
        .services()
        .store
        .view(|tx| {
            Ok(tx
                .table::<Purchases>()
                .referring(fixture::SSO_ORG_ID)
                .find(|p| p.app_id == fixture::APP_ID)
                .and_then(|p| p.pending.clone()))
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        pending.effective_date,
        Timestamp::parse("2026-03-05T00:00:00Z").unwrap()
    );
}

#[tokio::test]
async fn a_yearly_trial_converted_on_an_account_that_paid_since_renews_on_its_day() {
    // Given the SSO org on a yearly trial of the other App from January 1 to 15, and paying
    // monthly for the paid plan from January 5
    let server = market()
        .entry(
            json!({"kind": "marketplace_plan", "id": 7004, "app": "other-app",
                      "name": "Team", "price_model": "FLAT_RATE",
                      "monthly_price_in_cents": 500, "has_free_trial": true}),
        )
        .start()
        .await;
    let trial = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": "other-app", "account": fixture::SSO_ORG, "plan": 7004,
                         "billing_cycle": "yearly", "on_free_trial": true}),
            ),
        )
        .await;
    assert_eq!(trial.status, StatusCode::CREATED, "{:?}", trial.body);
    server.clock.advance(4 * 86_400);
    let paid = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "plan": PRO_PLAN_ID}),
            ),
        )
        .await;
    assert_eq!(paid.status, StatusCode::CREATED, "{:?}", paid.body);

    // When the trial converts on January 20
    server.clock.advance(15 * 86_400);
    let path = format!("marketplace_purchase/other-app/{}", fixture::SSO_ORG);
    let converted = server
        .admin(Method::PATCH, &path, Some(&json!({"on_free_trial": false})))
        .await;
    assert_eq!(converted.status, StatusCode::OK, "{:?}", converted.body);

    // Then it renews on the account's day, the 5th, a year on
    let purchase = server
        .server
        .services()
        .store
        .view(|tx| {
            Ok(tx
                .table::<Purchases>()
                .referring(fixture::SSO_ORG_ID)
                .find(|p| p.app_id == OTHER_APP_ID)
                .map(|p| Purchase::clone(p)))
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        purchase.next_billing_date,
        Timestamp::parse("2027-01-05T00:00:00Z").ok()
    );
}

#[tokio::test]
async fn turning_off_a_trial_that_already_ended_keeps_its_set_bill() {
    // Given the SSO org on a monthly trial that ended on January 15, billed on February 1
    let server = market()
        .entry(
            json!({"kind": "marketplace_purchase", "app": fixture::APP_SLUG,
                      "account": fixture::SSO_ORG, "plan": PRO_PLAN_ID,
                      "on_free_trial": true, "free_trial_ends_on": "2026-01-15T00:00:00Z",
                      "next_billing_date": "2026-02-01T00:00:00Z"}),
        )
        .start()
        .await;

    // When the trial is turned off on January 20
    server.clock.advance(19 * 86_400);
    let path = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::SSO_ORG
    );
    let ended = server
        .admin(Method::PATCH, &path, Some(&json!({"on_free_trial": false})))
        .await;
    assert_eq!(ended.status, StatusCode::OK, "{:?}", ended.body);

    // Then the bill stays on February 1, as the trial was over already
    let purchase = purchase_of(&server, fixture::SSO_ORG_ID);
    assert_eq!(
        purchase.next_billing_date,
        Timestamp::parse("2026-02-01T00:00:00Z").ok()
    );
}

#[tokio::test]
async fn a_trial_ended_early_on_an_account_without_a_bill_starts_billing_that_day() {
    // Given the SSO org on a monthly trial of the paid plan from January 1 to 15
    let server = market().start().await;
    let trial = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "plan": PRO_PLAN_ID, "on_free_trial": true}),
            ),
        )
        .await;
    assert_eq!(trial.status, StatusCode::CREATED, "{:?}", trial.body);

    // When it ends the trial on January 5
    server.clock.advance(4 * 86_400);
    let path = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::SSO_ORG
    );
    let ended = server
        .admin(Method::PATCH, &path, Some(&json!({"on_free_trial": false})))
        .await;
    assert_eq!(ended.status, StatusCode::OK, "{:?}", ended.body);

    // Then billing starts that day and the next bill is a month on
    let purchase = purchase_of(&server, fixture::SSO_ORG_ID);
    assert_eq!(
        purchase.next_billing_date,
        Timestamp::parse("2026-02-05T00:00:00Z").ok()
    );
}

#[tokio::test]
async fn a_move_to_yearly_billing_renews_on_the_accounts_yearly_date() {
    // Given the org paying monthly, due February 1, and yearly for the other App, due July 1
    let server = market()
        .entry(json!({"kind": "marketplace_purchase", "app": "other-app",
                      "account": fixture::ORG, "plan": OTHER_PLAN_ID, "unit_count": 1,
                      "billing_cycle": "yearly", "next_billing_date": "2026-07-01T00:00:00Z"}))
        .start()
        .await;

    // When the monthly purchase moves to yearly billing on January 20
    server.clock.advance(19 * 86_400);
    let acme = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::ORG
    );
    let changed = server
        .admin(
            Method::PATCH,
            &acme,
            Some(&json!({"billing_cycle": "yearly"})),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);

    // Then it renews with the other yearly purchase, not on the old monthly date
    let events = purchase_events(&server).await;
    let last = events.last().unwrap();
    assert_eq!(last["action"], "changed");
    assert_eq!(
        last["marketplace_purchase"]["next_billing_date"],
        "2026-07-01T00:00:00Z"
    );
    assert_eq!(last["marketplace_purchase"]["billing_cycle"], "yearly");
}

#[tokio::test]
async fn a_free_trial_does_not_set_the_billing_date_of_a_paid_purchase() {
    // Given the SSO org on a trial of the paid plan since January 1, ending on January 15
    let server = market().start().await;
    let trial = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "plan": PRO_PLAN_ID, "on_free_trial": true}),
            ),
        )
        .await;
    assert_eq!(trial.status, StatusCode::CREATED, "{:?}", trial.body);

    // When it buys a paid plan of the other App on January 5
    server.clock.advance(4 * 86_400);
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": "other-app", "account": fixture::SSO_ORG,
                         "plan": OTHER_PLAN_ID, "unit_count": 1})),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // Then it is first billed a month after the purchase, not when the trial ends
    let purchase = purchase_of(&server, fixture::SSO_ORG_ID);
    assert_eq!(purchase.app_id, OTHER_APP_ID);
    assert_eq!(
        purchase.next_billing_date,
        Timestamp::parse("2026-02-05T00:00:00Z").ok()
    );
}

#[tokio::test]
async fn an_upgrade_to_a_yearly_paid_plan_renews_on_the_accounts_yearly_date() {
    // Given alice on the free plan and paying yearly for the other App since January 1
    let server = market().start().await;
    let yearly = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": "other-app", "account": fixture::ALICE,
                         "plan": OTHER_PLAN_ID, "unit_count": 1,
                         "billing_cycle": "yearly"})),
        )
        .await;
    assert_eq!(yearly.status, StatusCode::CREATED, "{:?}", yearly.body);

    // When she moves to the yearly paid plan on February 15
    server.clock.advance(45 * 86_400);
    let alice = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::ALICE
    );
    let changed = server
        .admin(
            Method::PATCH,
            &alice,
            Some(&json!({"plan": PRO_PLAN_ID, "billing_cycle": "yearly"})),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);

    // Then it renews with the other on the account's yearly date
    let events = purchase_events(&server).await;
    assert_eq!(
        events.last().unwrap()["marketplace_purchase"]["next_billing_date"],
        "2027-01-01T00:00:00Z"
    );
}

#[tokio::test]
async fn a_yearly_trial_converts_to_the_accounts_yearly_date() {
    // Given bob, who renews a yearly plan on January 1, 2027, on a yearly trial of the other
    // App that ends on January 15
    let server = market()
        .entry(
            json!({"kind": "marketplace_plan", "id": 7004, "app": "other-app",
                      "name": "Team", "price_model": "FLAT_RATE",
                      "monthly_price_in_cents": 500, "has_free_trial": true}),
        )
        .start()
        .await;
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": "other-app", "account": fixture::BOB, "plan": 7004,
                         "billing_cycle": "yearly", "on_free_trial": true}),
            ),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // When the trial converts after it ended
    server.clock.advance(19 * 86_400);
    let bob = format!("marketplace_purchase/other-app/{}", fixture::BOB);
    let changed = server
        .admin(Method::PATCH, &bob, Some(&json!({"on_free_trial": false})))
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);

    // Then it renews on the account's yearly date
    let purchase = purchase_of(&server, fixture::BOB_ID);
    assert_eq!(purchase.app_id, OTHER_APP_ID);
    assert_eq!(
        purchase.next_billing_date,
        Timestamp::parse("2027-01-01T00:00:00Z").ok()
    );
}

#[tokio::test]
async fn a_free_plan_costs_nothing_and_a_pending_change_changes_something() {
    // Given the listing
    let server = market().start().await;

    // When a free plan with a price is seeded
    let priced = server
        .admin(
            Method::POST,
            "marketplace_plan",
            Some(
                &json!({"app": fixture::APP_SLUG, "name": "Odd", "price_model": "FREE",
                         "monthly_price_in_cents": 1099}),
            ),
        )
        .await;

    // Then it is refused
    assert_eq!(priced.status, StatusCode::UNPROCESSABLE_ENTITY);

    // When a per-unit plan names no unit
    let unnamed = server
        .admin(
            Method::POST,
            "marketplace_plan",
            Some(
                &json!({"app": fixture::APP_SLUG, "name": "Seats", "price_model": "PER_UNIT",
                         "monthly_price_in_cents": 100}),
            ),
        )
        .await;

    // Then it is refused too
    assert_eq!(unnamed.status, StatusCode::UNPROCESSABLE_ENTITY);

    // When a pending change names the plan the org already has
    let acme = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::ORG
    );
    let same = server
        .admin(
            Method::PATCH,
            &acme,
            Some(&json!({"plan": PRO_PLAN_ID, "pending": true})),
        )
        .await;

    // Then it is refused, as nothing would change
    assert_eq!(same.status, StatusCode::UNPROCESSABLE_ENTITY);

    // When a new purchase comes with a scheduled change to the plan it buys
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(
                &json!({"app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                         "plan": PRO_PLAN_ID, "pending": {"plan": PRO_PLAN_ID}}),
            ),
        )
        .await;

    // Then it is refused too
    assert_eq!(bought.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_cancel_for_an_organization_without_an_admin_names_the_buyer() {
    // Given an organization without an admin whose member bob bought the paid plan
    let server = market()
        .entry(json!({"kind": "org", "login": "no-admins",
                      "members": [{"login": fixture::BOB}]}))
        .start()
        .await;
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": fixture::APP_SLUG, "account": "no-admins",
                         "plan": PRO_PLAN_ID, "sender": fixture::BOB})),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // When the purchase is cancelled without a sender
    let cancelled = server
        .admin(
            Method::DELETE,
            &format!("marketplace_purchase/{}/no-admins", fixture::APP_SLUG),
            None,
        )
        .await;
    assert_eq!(cancelled.status, StatusCode::NO_CONTENT);

    // Then the event names bob, a user, and never the organization
    let events = purchase_events(&server).await;
    let cancel = events.last().unwrap();
    assert_eq!(cancel["action"], "cancelled");
    assert_eq!(cancel["sender"]["login"], fixture::BOB);
    assert_eq!(cancel["sender"]["type"], "User");
}

#[tokio::test]
async fn a_seeded_purchase_can_hold_a_scheduled_change() {
    // Given a seeded purchase of the paid plan with a downgrade already scheduled
    let server = market()
        .entry(
            json!({"kind": "marketplace_purchase", "app": fixture::APP_SLUG,
                      "account": fixture::SSO_ORG, "plan": PRO_PLAN_ID,
                      "pending": {"plan": FREE_PLAN_ID,
                                  "effective_date": "2026-02-01T00:00:00Z"}}),
        )
        .start()
        .await;

    // When the App reads the account
    let read = ok(&app(&server)
        .get(&format!(
            "marketplace_listing/accounts/{}",
            fixture::SSO_ORG_ID
        ))
        .await);

    // Then the scheduled change is there, and loading the seed sent nothing
    assert_eq!(
        read["marketplace_pending_change"]["plan"]["id"],
        FREE_PLAN_ID
    );
    assert_eq!(
        read["marketplace_pending_change"]["effective_date"],
        "2026-02-01T00:00:00Z"
    );
    assert_eq!(purchase_events(&server).await.len(), 0);
}

#[tokio::test]
async fn a_downgrade_scheduled_late_takes_effect_at_the_end_of_the_current_cycle() {
    // Given carol's monthly purchase of January 1, first billed on February 1
    let server = market().start().await;
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": fixture::APP_SLUG, "account": fixture::CAROL,
                         "plan": PRO_PLAN_ID})),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // When a downgrade is scheduled on April 10 without a date
    server.clock.advance(99 * 86_400);
    let carol = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::CAROL
    );
    let pending = server
        .admin(
            Method::PATCH,
            &carol,
            Some(&json!({"plan": FREE_PLAN_ID, "pending": true})),
        )
        .await;
    assert_eq!(pending.status, StatusCode::OK, "{:?}", pending.body);

    // Then it takes effect on May 1, when the current cycle ends, and the coming state the App
    // is told about bills on that day too
    let purchase = purchase_of(&server, fixture::CAROL_ID);
    assert_eq!(
        purchase.pending.map(|change| change.effective_date),
        Timestamp::parse("2026-05-01T00:00:00Z").ok()
    );
    let events = purchase_events(&server).await;
    let coming = events.last().unwrap();
    assert_eq!(coming["action"], "pending_change");
    assert_eq!(
        coming["marketplace_purchase"]["next_billing_date"],
        "2026-05-01T00:00:00Z"
    );
}

#[tokio::test]
async fn a_scheduled_downgrade_from_a_trial_applies_and_ends_the_trial() {
    // Given carol on a trial of the paid plan, with a downgrade to the free plan scheduled
    let server = market().start().await;
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": fixture::APP_SLUG, "account": fixture::CAROL,
                         "plan": PRO_PLAN_ID, "on_free_trial": true})),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);
    let carol = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::CAROL
    );
    let pending = server
        .admin(
            Method::PATCH,
            &carol,
            Some(&json!({"plan": FREE_PLAN_ID, "pending": true})),
        )
        .await;
    assert_eq!(pending.status, StatusCode::OK, "{:?}", pending.body);

    // When the change takes effect with an empty change
    let applied = server.admin(Method::PATCH, &carol, Some(&json!({}))).await;

    // Then the free plan holds without a trial, which the free plan does not offer
    assert_eq!(applied.status, StatusCode::OK, "{:?}", applied.body);
    let read = ok(&app(&server)
        .get(&format!(
            "marketplace_listing/accounts/{}",
            fixture::CAROL_ID
        ))
        .await);
    assert_eq!(read["marketplace_purchase"]["plan"]["id"], FREE_PLAN_ID);
    assert_eq!(read["marketplace_purchase"]["on_free_trial"], false);
    assert_eq!(
        read["marketplace_purchase"]["free_trial_ends_on"],
        Value::Null
    );
}

#[tokio::test]
async fn a_per_seat_purchase_needs_its_seats_and_a_trial_gets_its_end() {
    // Given the listing with a per-seat plan of the other App
    let server = market().start().await;

    // When an account buys the per-seat plan without a seat count
    let unseated = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": "other-app", "account": fixture::BOB, "plan": OTHER_PLAN_ID})),
        )
        .await;

    // Then it is refused, as the list reports the seats bought
    assert_eq!(unseated.status, StatusCode::UNPROCESSABLE_ENTITY);

    // When an account starts a free trial without an end
    let trial = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": fixture::APP_SLUG, "account": fixture::CAROL,
                         "plan": PRO_PLAN_ID, "on_free_trial": true})),
        )
        .await;
    assert_eq!(trial.status, StatusCode::CREATED, "{:?}", trial.body);

    // Then the trial ends 14 days later, GitHub's trial length
    let read = ok(&app(&server)
        .get(&format!(
            "marketplace_listing/accounts/{}",
            fixture::CAROL_ID
        ))
        .await);
    assert_eq!(
        read["marketplace_purchase"]["free_trial_ends_on"],
        "2026-01-15T00:00:00Z"
    );

    // And the first bill comes when the trial ends, as GitHub bills a trial's first payment
    assert_eq!(
        read["marketplace_purchase"]["next_billing_date"],
        "2026-01-15T00:00:00Z"
    );

    // When the trial's end moves
    let carol = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::CAROL
    );
    let moved = server
        .admin(
            Method::PATCH,
            &carol,
            Some(&json!({"free_trial_ends_on": "2026-01-18T00:00:00Z"})),
        )
        .await;
    assert_eq!(moved.status, StatusCode::OK, "{:?}", moved.body);

    // Then the first bill moves with it
    let read = ok(&app(&server)
        .get(&format!(
            "marketplace_listing/accounts/{}",
            fixture::CAROL_ID
        ))
        .await);
    assert_eq!(
        read["marketplace_purchase"]["next_billing_date"],
        "2026-01-18T00:00:00Z"
    );

    // When the trial is turned off
    let off = server
        .admin(
            Method::PATCH,
            &carol,
            Some(&json!({"on_free_trial": false})),
        )
        .await;
    assert_eq!(off.status, StatusCode::OK, "{:?}", off.body);

    // Then it has no end any more, as GitHub pairs no trial with no end, and it bills on
    // carol's billing date, February 1, rather than at the trial's old end
    let read = ok(&app(&server)
        .get(&format!(
            "marketplace_listing/accounts/{}",
            fixture::CAROL_ID
        ))
        .await);
    assert_eq!(
        read["marketplace_purchase"]["free_trial_ends_on"],
        Value::Null
    );
    assert_eq!(
        read["marketplace_purchase"]["next_billing_date"],
        "2026-02-01T00:00:00Z"
    );

    for body in [
        json!({"plan": FREE_PLAN_ID, "on_free_trial": true}),
        json!({"plan": FREE_PLAN_ID, "effective_date": "2026-03-01T00:00:00Z"}),
    ] {
        // When a trial goes on a plan without one, or a date comes with a change at once
        let answer = server.admin(Method::PATCH, &carol, Some(&body)).await;

        // Then the change is refused
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
}

#[tokio::test]
async fn the_stubbed_marketplace_reads_serve_githubs_fixed_data() {
    // Given an App without any listing data
    let server = builder().start().await;

    // When a user lists the stubbed subscriptions
    let mine = ok(&GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .get("user/marketplace_purchases/stubbed?per_page=1&page=2")
        .await);
    assert_eq!(mine.as_array().map(Vec::len), Some(2));

    // Then they are the fixed purchases that live GitHub answers, both on one page whatever the
    // page asked (gh api 'user/marketplace_purchases/stubbed?per_page=1&page=2', 2026-12-02)
    assert_eq!(mine[0]["account"]["login"], "github");
    assert_eq!(mine[0]["account"]["id"], 4);
    assert_eq!(
        mine[0]["account"]["organization_billing_email"],
        "billing@github.com"
    );
    assert_eq!(mine[0]["plan"]["id"], 9);
    assert_eq!(mine[0]["plan"]["name"], "Pro");
    assert_eq!(mine[1]["account"]["login"], "test");
    assert_eq!(mine[1]["account"]["email"], "test@example.com");
    assert_eq!(mine[1]["plan"]["price_model"], "FREE");

    // When the App reads the stubbed plans, accounts and one account
    let plans = ok(&app(&server).get("marketplace_listing/stubbed/plans").await);
    let accounts = ok(&app(&server)
        .get("marketplace_listing/stubbed/plans/9/accounts")
        .await);
    let github = ok(&app(&server)
        .get("marketplace_listing/stubbed/accounts/4")
        .await);
    let unknown = app(&server)
        .get("marketplace_listing/stubbed/accounts/5")
        .await;

    // Then they serve the same fixed data
    assert_eq!(plans.as_array().map(Vec::len), Some(2));
    assert_eq!(accounts[0]["login"], "github");
    assert_eq!(github["marketplace_purchase"]["plan"]["id"], 9);
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
}

async fn purchase_events(server: &TestServer) -> Vec<Value> {
    server
        .deliveries_in_queue_order()
        .await
        .iter()
        .filter(|d| d.header("x-github-event") == "marketplace_purchase")
        .map(|d| {
            assert!(d.signed_with(fixture::WEBHOOK_SECRET));
            d.json()
        })
        .collect()
}

#[tokio::test]
async fn the_admin_api_buys_changes_and_cancels_a_plan_and_the_app_gets_each_event() {
    // Given the App's listing
    let server = market().start().await;
    let carol = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::CAROL
    );

    // When carol buys the free plan
    let bought = server
        .admin(
            Method::POST,
            "marketplace_purchase",
            Some(&json!({"app": fixture::APP_SLUG, "account": fixture::CAROL,
                         "plan": FREE_PLAN_ID, "unit_count": 2})),
        )
        .await;
    assert_eq!(bought.status, StatusCode::CREATED, "{:?}", bought.body);

    // And upgrades to the paid plan at once
    let changed = server
        .admin(Method::PATCH, &carol, Some(&json!({"plan": PRO_PLAN_ID})))
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);

    // And asks to go back to the free plan at the end of the cycle
    let pending = server
        .admin(
            Method::PATCH,
            &carol,
            Some(&json!({"plan": FREE_PLAN_ID, "pending": true,
                         "effective_date": "2026-02-01T00:00:00Z"})),
        )
        .await;
    assert_eq!(pending.status, StatusCode::OK, "{:?}", pending.body);
    let listed = ok(&app(&server)
        .get(&format!(
            "marketplace_listing/accounts/{}",
            fixture::CAROL_ID
        ))
        .await);
    assert_eq!(
        listed["marketplace_pending_change"]["plan"]["id"],
        FREE_PLAN_ID
    );
    assert_eq!(listed["marketplace_purchase"]["plan"]["id"], PRO_PLAN_ID);
    assert_eq!(listed["marketplace_purchase"]["unit_count"], Value::Null);

    // And takes the request back, and then cancels
    let kept = server
        .admin(Method::DELETE, &format!("{carol}/pending_change"), None)
        .await;
    assert_eq!(kept.status, StatusCode::NO_CONTENT);
    let cancelled = server.admin(Method::DELETE, &carol, None).await;
    assert_eq!(cancelled.status, StatusCode::NO_CONTENT);

    // Then the App got one signed event for each step, in order
    let events = purchase_events(&server).await;
    let actions: Vec<&str> = events
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        actions,
        [
            "purchased",
            "changed",
            "pending_change",
            "pending_change_cancelled",
            "cancelled"
        ]
    );
    assert_eq!(
        events[0]["marketplace_purchase"]["plan"]["id"],
        FREE_PLAN_ID
    );
    assert_eq!(
        events[0]["marketplace_purchase"]["account"]["login"],
        fixture::CAROL
    );
    assert_eq!(events[0]["sender"]["login"], fixture::CAROL);
    assert_eq!(events[0]["effective_date"], "2026-01-01T00:00:00Z");
    assert_eq!(
        events[0]["marketplace_purchase"]["next_billing_date"],
        "2026-02-01T00:00:00Z"
    );
    assert_eq!(events[1]["marketplace_purchase"]["plan"]["id"], PRO_PLAN_ID);
    assert_eq!(
        events[1]["previous_marketplace_purchase"]["plan"]["id"],
        FREE_PLAN_ID
    );
    assert_eq!(events[2]["effective_date"], "2026-02-01T00:00:00Z");
    assert_eq!(
        events[2]["marketplace_purchase"]["plan"]["id"],
        FREE_PLAN_ID
    );
    assert_eq!(
        events[2]["previous_marketplace_purchase"]["plan"]["id"],
        PRO_PLAN_ID
    );
    assert_eq!(events[4]["marketplace_purchase"]["plan"]["id"], PRO_PLAN_ID);
    assert_eq!(events[4]["marketplace_purchase"]["unit_count"], 0);

    // And carol has no purchase left
    let gone = app(&server)
        .get(&format!(
            "marketplace_listing/accounts/{}",
            fixture::CAROL_ID
        ))
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_change_at_once_without_a_plan_applies_the_pending_change() {
    // Given the org's paid plan with a pending downgrade to the free plan
    let server = market().start().await;
    let acme = format!(
        "marketplace_purchase/{}/{}",
        fixture::APP_SLUG,
        fixture::ORG
    );
    let pending = server
        .admin(
            Method::PATCH,
            &acme,
            Some(&json!({"plan": FREE_PLAN_ID, "pending": true, "billing_cycle": "yearly"})),
        )
        .await;
    assert_eq!(pending.status, StatusCode::OK, "{:?}", pending.body);

    // When the change takes effect after the billing date of 2026-02-01 passed, without naming
    // the plan again or a sender
    let start = server.clock.now();
    server.clock.advance(40 * 86_400);
    let applied = server.admin(Method::PATCH, &acme, Some(&json!({}))).await;
    assert_eq!(applied.status, StatusCode::OK, "{:?}", applied.body);
    server.clock.set(start);

    // Then the org is on the free plan, nothing is pending, and the App got changed from the
    // org's admin, as a sender is a user
    let read = ok(&app(&server)
        .get(&format!("marketplace_listing/accounts/{}", fixture::ORG_ID))
        .await);
    assert_eq!(read["marketplace_purchase"]["plan"]["id"], FREE_PLAN_ID);
    assert_eq!(read["marketplace_pending_change"], Value::Null);
    assert_eq!(read["marketplace_purchase"]["billing_cycle"], "yearly");
    assert_eq!(
        read["marketplace_purchase"]["next_billing_date"],
        "2027-02-01T00:00:00Z"
    );
    let events = purchase_events(&server).await;
    assert_eq!(events.last().unwrap()["action"], "changed");
    assert_eq!(
        events.last().unwrap()["previous_marketplace_purchase"]["plan"]["id"],
        PRO_PLAN_ID
    );
    assert_eq!(events.last().unwrap()["sender"]["login"], fixture::ALICE);
}

#[tokio::test]
async fn a_new_marketplace_or_manifest_object_takes_only_a_free_id() {
    // Given the listing, whose plans hold given IDs
    let server = market().start().await;

    for (kind, body) in [
        (
            "marketplace_plan",
            json!({"id": fixture::APP_ID, "app": fixture::APP_SLUG, "name": "Taken",
                   "price_model": "FREE"}),
        ),
        (
            "installation_request",
            json!({"id": PRO_PLAN_ID, "app": fixture::APP_SLUG, "account": fixture::SSO_ORG,
                   "requester": fixture::BOB}),
        ),
        (
            "marketplace_plan",
            json!({"id": -1, "app": fixture::APP_SLUG, "name": "Negative",
                   "price_model": "FREE"}),
        ),
    ] {
        // When the admin API creates an object with a taken or non-positive ID
        let answer = server.admin(Method::POST, kind, Some(&body)).await;

        // Then it is refused, as every given ID must be above the ID sequence
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
}

fn rows(server: &TestServer) -> [usize; 5] {
    server
        .server
        .services()
        .store
        .view(|tx| {
            Ok([
                tx.table::<Plans>().len(),
                tx.table::<Purchases>().len(),
                tx.table::<InstallationRequests>().len(),
                tx.table::<Manifests>().len(),
                tx.table::<AppHookConfigs>().len(),
            ])
        })
        .unwrap_or_else(|e| panic!("count the rows: {e:?}"))
}

#[tokio::test]
async fn deleting_the_owner_of_an_app_or_an_account_leaves_none_of_their_rows() {
    // Given the org's App with a listing, a changed webhook configuration and an installation
    // request, and alice's manifest, purchase and request
    let server = market()
        .entry(json!({"kind": "org", "login": "guild", "members": [{"login": fixture::ALICE}]}))
        .entry(json!({"kind": "installation_request", "app": "other-app",
                      "account": "guild", "requester": fixture::ALICE}))
        .entry(
            json!({"kind": "installation_request", "app": fixture::APP_SLUG,
                      "account": fixture::ORG, "requester": fixture::BOB}),
        )
        .entry(manifest(
            CODE,
            "Octo App",
            fixture::ALICE,
            "https://example.com/hook",
        ))
        .start()
        .await;
    let answer = app(&server)
        .call_json(
            Method::PATCH,
            "app/hook/config",
            &json!({"content_type": "form"}),
        )
        .await;
    ok(&answer);
    assert_eq!(rows(&server), [3, 4, 2, 1, 1]);

    // When alice is deleted
    let deleted = server
        .admin(Method::DELETE, &format!("user/{}", fixture::ALICE), None)
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{:?}", deleted.body);

    // Then her App's plan and purchase, her purchase, her manifest and the request she made
    // are gone
    assert_eq!(rows(&server), [2, 2, 1, 0, 1]);

    // When the org that owns the fixture App is deleted
    let deleted = server
        .admin(Method::DELETE, &format!("org/{}", fixture::ORG), None)
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{:?}", deleted.body);

    // Then nothing of the App is left
    assert_eq!(rows(&server), [0, 0, 0, 0, 0]);
}
