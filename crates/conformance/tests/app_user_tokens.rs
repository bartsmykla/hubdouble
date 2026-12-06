use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use http::header::AUTHORIZATION;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use hubdouble_model::{Clock, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, Builder, GoGithub, TestServer, fixture, validate};
use serde_json::{Value, json};

const CLIENT_ID: &str = "Iv23lifixtureclient0";
const CLIENT_SECRET: &str = "fixture-client-secret";
const OTHER_CLIENT_ID: &str = "Iv23liotherclient000";
const OTHER_CLIENT_SECRET: &str = "other-client-secret";
const OTHER_APP_ID: i64 = 4002;
const SSO_INSTALLATION_ID: i64 = 5002;
const ALICE_ACCESS: &str = "ghu_a11ce000000000000000000000000000000";
const ALICE_SECOND: &str = "ghu_a11ce000000000000000000000000000002";
const ALICE_REFRESH: &str = "ghr_a11ce000000000000000000000000000000";
const BOB_ACCESS: &str = "ghu_b0b00000000000000000000000000000000";
const CAROL_ACCESS: &str = "ghu_ca401000000000000000000000000000000";
const OTHER_APP_ACCESS: &str = "ghu_07he4000000000000000000000000000000";
const USER_TOKEN_SECONDS: i64 = 8 * 3600;

fn setup() -> Builder {
    let mut seed = fixture::seed();
    for entry in &mut seed {
        if entry["kind"] == "app" {
            entry["client_id"] = json!(CLIENT_ID);
            entry["client_secret"] = json!(CLIENT_SECRET);
        }
        if entry["kind"] == "app" || entry["kind"] == "installation" {
            entry["permissions"]["members"] = json!("read");
        }
    }
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for entry in seed {
        builder = builder.entry(entry);
    }
    builder
        .entry(json!({
            "kind": "app", "id": OTHER_APP_ID, "slug": "other-app", "owner": fixture::ALICE,
            "client_id": OTHER_CLIENT_ID, "client_secret": OTHER_CLIENT_SECRET,
            "public_key": fixture::APP_PUBLIC_KEY
        }))
        .entry(json!({
            "kind": "installation", "id": SSO_INSTALLATION_ID, "app": fixture::APP_SLUG,
            "account": fixture::SSO_ORG, "suspended": true
        }))
}

fn insert(server: &TestServer, value: &str, kind: TokenKind, app_id: i64, user_id: i64) {
    let now = server.clock.now();
    let seconds = if kind == TokenKind::User {
        USER_TOKEN_SECONDS
    } else {
        184 * 86_400
    };
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: value.to_owned(),
                kind,
                app_id: Some(app_id),
                installation_id: None,
                user_id: Some(user_id),
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: Vec::new(),
                expires_at: Some(now.plus_seconds(seconds)),
                revoked: false,
                owner_seeded: false,
                created_at: now,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("add the token {value}: {e:?}"));
}

async fn started() -> TestServer {
    let server = setup().start().await;
    for (value, kind, app, user) in [
        (
            ALICE_ACCESS,
            TokenKind::User,
            fixture::APP_ID,
            fixture::ALICE_ID,
        ),
        (
            ALICE_SECOND,
            TokenKind::User,
            fixture::APP_ID,
            fixture::ALICE_ID,
        ),
        (
            ALICE_REFRESH,
            TokenKind::Refresh,
            fixture::APP_ID,
            fixture::ALICE_ID,
        ),
        (
            BOB_ACCESS,
            TokenKind::User,
            fixture::APP_ID,
            fixture::BOB_ID,
        ),
        (
            CAROL_ACCESS,
            TokenKind::User,
            fixture::APP_ID,
            fixture::CAROL_ID,
        ),
        (
            OTHER_APP_ACCESS,
            TokenKind::User,
            OTHER_APP_ID,
            fixture::ALICE_ID,
        ),
    ] {
        insert(&server, value, kind, app, user);
    }
    server
}

fn basic(id: &str, secret: &str) -> HeaderMap {
    let value = format!("Basic {}", STANDARD.encode(format!("{id}:{secret}")));
    let mut headers = HeaderMap::new();
    let value = HeaderValue::from_str(&value).unwrap_or_else(|e| panic!("encode {id}: {e}"));
    headers.insert(AUTHORIZATION, value);
    headers
}

async fn send(
    server: &TestServer,
    method: Method,
    path: &str,
    body: &Value,
    headers: HeaderMap,
) -> Answer {
    let mut bytes = serde_json::to_vec(body).unwrap_or_else(|e| panic!("encode the body: {e}"));
    bytes.push(b'\n');
    GoGithub::new(server)
        .call_json_headers(method, path, bytes, headers)
        .await
}

async fn as_app(server: &TestServer, method: Method, suffix: &str, body: &Value) -> Answer {
    let path = format!("applications/{CLIENT_ID}/{suffix}");
    send(server, method, &path, body, basic(CLIENT_ID, CLIENT_SECRET)).await
}

async fn check(server: &TestServer, token: &str) -> Answer {
    as_app(
        server,
        Method::POST,
        "token",
        &json!({"access_token": token}),
    )
    .await
}

fn ok(answer: &Answer) -> Value {
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    answer.json()
}

async fn bearer_status(server: &TestServer, token: &str) -> StatusCode {
    GoGithub::new(server)
        .with_token(token)
        .get("user/installations")
        .await
        .status
}

const ROUTES: [(Method, &str); 5] = [
    (Method::POST, "token"),
    (Method::PATCH, "token"),
    (Method::DELETE, "token"),
    (Method::DELETE, "grant"),
    (Method::POST, "token/scoped"),
];

#[tokio::test]
async fn an_app_checks_a_user_token_with_its_client_credentials() {
    // Given a user access token that the App holds for alice
    let server = started().await;

    // When the App checks it with its client ID and secret as Basic credentials
    let authorization = ok(&check(&server, ALICE_ACCESS).await);

    // Then the answer names the token, the App and the user, without scopes or an installation
    assert_eq!(authorization["token"], ALICE_ACCESS);
    assert_eq!(authorization["token_last_eight"], "00000000");
    assert_eq!(
        authorization["hashed_token"].as_str().map(str::len),
        Some(64)
    );
    assert_eq!(authorization["scopes"], json!([]));
    assert_eq!(authorization["app"]["client_id"], CLIENT_ID);
    assert_eq!(authorization["app"]["name"], "Fixture App");
    assert_eq!(authorization["user"]["login"], fixture::ALICE);
    assert_eq!(authorization["installation"], Value::Null);
    assert_eq!(authorization["created_at"], "2026-01-01T00:00:00Z");
    assert_eq!(authorization["expires_at"], "2026-01-01T08:00:00Z");

    // When the body holds a property that the check does not read, set to null
    let answer = as_app(
        &server,
        Method::POST,
        "token",
        &json!({"access_token": ALICE_ACCESS, "repository_ids": null}),
    )
    .await;

    // Then the check answers, as its request schema leaves other properties open
    assert_eq!(answer.status, StatusCode::OK);

    // When the token is not a valid user access token of the App: an unknown value, a refresh
    // token, a classic token, and a token of another App
    for token in [
        "ghu_unknown",
        ALICE_REFRESH,
        fixture::ALICE_TOKEN,
        OTHER_APP_ACCESS,
    ] {
        let answer = check(&server, token).await;

        // Then GitHub answers 404, as its docs say for an invalid token
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{token}");
    }

    // When the token has expired
    server.clock.advance(USER_TOKEN_SECONDS);

    // Then it is invalid too
    assert_eq!(
        check(&server, ALICE_ACCESS).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_token_routes_need_the_client_credentials_of_the_named_app_and_a_token() {
    // Given two Apps, each with its client ID and secret
    let server = started().await;
    let body = json!({"access_token": ALICE_ACCESS, "target": fixture::ORG});

    for (method, suffix) in ROUTES {
        let path = format!("applications/{CLIENT_ID}/{suffix}");

        // When the request has no credentials, a bearer token, or a wrong secret
        let mut bearer = HeaderMap::new();
        bearer.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", fixture::ALICE_TOKEN)).unwrap(),
        );
        for headers in [
            HeaderMap::new(),
            bearer,
            basic(CLIENT_ID, "wrong"),
            basic("Iv23liunknown", CLIENT_SECRET),
        ] {
            let answer = send(&server, method.clone(), &path, &body, headers).await;

            // Then the caller is not authenticated
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{method} {suffix}");
        }

        // When another App names this App's client ID with its own credentials
        let headers = basic(OTHER_CLIENT_ID, OTHER_CLIENT_SECRET);
        let answer = send(&server, method.clone(), &path, &body, headers).await;

        // Then there is nothing to find
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method} {suffix}");

        // When the body has no token, is an array that holds one, or sets a field to null
        for malformed in [
            json!({}),
            json!([ALICE_ACCESS]),
            json!({"access_token": null, "target": fixture::ORG}),
        ] {
            let answer = as_app(&server, method.clone(), suffix, &malformed).await;

            // Then the body is invalid
            assert_eq!(
                answer.status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{method} {suffix} {malformed}"
            );
        }
    }

    // Then no refused request changed the token
    assert_eq!(check(&server, ALICE_ACCESS).await.status, StatusCode::OK);
    assert_eq!(server.deliveries_in_queue_order().await.len(), 0);
}

#[tokio::test]
async fn resetting_a_token_replaces_it_and_deleting_a_token_revokes_only_it() {
    // Given two user access tokens that the App holds for alice
    let server = started().await;

    // When the App resets the first
    let answer = as_app(
        &server,
        Method::PATCH,
        "token",
        &json!({"access_token": ALICE_ACCESS}),
    )
    .await;

    // Then a new token of the same user takes its place at once
    let authorization = ok(&answer);
    let fresh = authorization["token"].as_str().unwrap().to_owned();
    assert_ne!(fresh, ALICE_ACCESS);
    assert!(fresh.starts_with("ghu_"), "{fresh}");
    assert_eq!(authorization["user"]["login"], fixture::ALICE);
    assert_eq!(authorization["expires_at"], "2026-01-01T08:00:00Z");
    assert_eq!(
        check(&server, ALICE_ACCESS).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        bearer_status(&server, ALICE_ACCESS).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(ok(&check(&server, &fresh).await)["token"], fresh);
    assert_eq!(bearer_status(&server, &fresh).await, StatusCode::OK);

    // When the App resets the old value again
    let again = as_app(
        &server,
        Method::PATCH,
        "token",
        &json!({"access_token": ALICE_ACCESS}),
    )
    .await;

    // Then it is an invalid token
    assert_eq!(again.status, StatusCode::NOT_FOUND);

    // When the App deletes the new token
    let answer = as_app(
        &server,
        Method::DELETE,
        "token",
        &json!({"access_token": fresh}),
    )
    .await;

    // Then that token is gone, alice's other token stays, and no event is sent
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(check(&server, &fresh).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        bearer_status(&server, &fresh).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(check(&server, ALICE_SECOND).await.status, StatusCode::OK);
    assert_eq!(server.deliveries_in_queue_order().await.len(), 0);

    // When the App deletes it again
    let again = as_app(
        &server,
        Method::DELETE,
        "token",
        &json!({"access_token": fresh}),
    )
    .await;

    // Then it is an invalid token
    assert_eq!(again.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn deleting_an_authorization_revokes_every_token_of_the_user_and_tells_the_app() {
    // Given two access tokens and a refresh token that the App holds for alice, and one for bob
    let server = started().await;

    // When the App deletes the grant of the owner of one of alice's tokens
    let answer = as_app(
        &server,
        Method::DELETE,
        "grant",
        &json!({"access_token": ALICE_ACCESS}),
    )
    .await;

    // Then the App gets the authorization event in alice's name
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let deliveries = server.deliveries_in_queue_order().await;
    let [delivery] = &deliveries[..] else {
        panic!("expected one delivery, got {deliveries:?}");
    };
    assert_eq!(
        delivery.header("X-GitHub-Event"),
        "github_app_authorization"
    );
    assert!(delivery.signed_with(fixture::WEBHOOK_SECRET));
    let payload = delivery.json();
    assert_eq!(payload["action"], "revoked");
    assert_eq!(payload["sender"]["login"], fixture::ALICE);
    validate::webhook_payload("github_app_authorization", Some("revoked"), &payload)
        .unwrap_or_else(|errors| panic!("{errors:?}"));

    // Then every token of alice for the App is revoked, the refresh token included
    for token in [ALICE_ACCESS, ALICE_SECOND] {
        assert_eq!(
            check(&server, token).await.status,
            StatusCode::NOT_FOUND,
            "{token}"
        );
        assert_eq!(
            bearer_status(&server, token).await,
            StatusCode::UNAUTHORIZED
        );
    }
    let revoked = server
        .server
        .services()
        .store
        .view(|tx| {
            Ok(tx
                .table::<Tokens>()
                .by_value(ALICE_REFRESH)
                .map(|t| t.revoked))
        })
        .unwrap();
    assert_eq!(revoked, Some(true));

    // Then bob's token, and alice's token of another App, stay
    assert_eq!(check(&server, BOB_ACCESS).await.status, StatusCode::OK);
    assert_eq!(
        bearer_status(&server, OTHER_APP_ACCESS).await,
        StatusCode::OK
    );

    // When the App deletes the grant again with the revoked token
    let again = as_app(
        &server,
        Method::DELETE,
        "grant",
        &json!({"access_token": ALICE_ACCESS}),
    )
    .await;

    // Then it is an invalid token, and no second event is sent
    assert_eq!(again.status, StatusCode::NOT_FOUND);
    assert_eq!(server.deliveries_in_queue_order().await.len(), 0);
}

async fn scope(server: &TestServer, body: &Value) -> Answer {
    as_app(server, Method::POST, "token/scoped", body).await
}

#[tokio::test]
async fn a_scoped_token_reaches_one_installation_its_repositories_and_permissions() {
    // Given alice's user access token, which reaches the installation on acme, and an issue
    let server = started().await;
    let whole = GoGithub::new(&server).with_token(ALICE_ACCESS);
    let listed = format!(
        "user/installations/{}/repositories",
        fixture::INSTALLATION_ID
    );
    assert_eq!(ok(&whole.get("user/installations").await)["total_count"], 2);

    // When the App scopes it to acme, the public repository and read access to issues
    let answer = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
                "repositories": [fixture::PUBLIC_REPO], "permissions": {"issues": "read"}}),
    )
    .await;

    // Then the answer holds a new token with the scope as its installation
    let authorization = ok(&answer);
    let scoped = authorization["token"].as_str().unwrap().to_owned();
    assert_ne!(scoped, ALICE_ACCESS);
    assert!(scoped.starts_with("ghu_"), "{scoped}");
    assert_eq!(authorization["user"]["login"], fixture::ALICE);
    let installation = &authorization["installation"];
    assert_eq!(
        installation["permissions"],
        json!({"issues": "read", "metadata": "read"})
    );
    assert_eq!(installation["repository_selection"], "selected");
    assert_eq!(installation["account"]["login"], fixture::ORG);
    assert_eq!(installation["single_file_name"], Value::Null);
    assert_eq!(
        ok(&check(&server, &scoped).await)["installation"],
        *installation
    );

    // Then the scoped token sees only that installation and that repository
    let narrow = GoGithub::new(&server).with_token(&scoped);
    let installations = ok(&narrow.get("user/installations").await);
    assert_eq!(installations["total_count"], 1);
    assert_eq!(
        installations["installations"][0]["id"],
        fixture::INSTALLATION_ID
    );
    let repositories = ok(&narrow.get(&listed).await);
    assert_eq!(repositories["total_count"], 1);
    assert_eq!(repositories["repository_selection"], "selected");
    assert_eq!(repositories["repositories"][0]["full_name"], "acme/public");

    // Then it holds the permission it was given, and no more: the installation may write
    // issues, the scoped token only reads them
    let issue = json!({"title": "scoped"});
    let refused = narrow.post("repos/acme/public/issues", &issue).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(
        refused.header("x-accepted-github-permissions"),
        "issues=write"
    );
    assert_eq!(
        narrow.get("repos/acme/public/issues").await.status,
        StatusCode::OK
    );
    assert_eq!(
        whole.post("repos/acme/public/issues", &issue).await.status,
        StatusCode::CREATED
    );

    // Then the first token still works, as the scoped one is a new token
    assert_eq!(check(&server, ALICE_ACCESS).await.status, StatusCode::OK);

    // Then the admin read of the user lists both tokens
    let listed = server.admin(Method::GET, "user/alice", None).await.json();
    let values: Vec<&str> = listed["tokens"]
        .as_array()
        .map_or_default(|tokens| tokens.iter().filter_map(|t| t["token"].as_str()).collect());
    assert!(values.contains(&ALICE_ACCESS), "{values:?}");
    assert!(values.contains(&scoped.as_str()), "{values:?}");

    // When the App scopes by the ID of the account, with repository IDs
    let by_id = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target_id": fixture::ORG_ID,
                "repository_ids": [fixture::PUBLIC_REPO_ID]}),
    )
    .await;

    // Then the token keeps the permissions of the installation
    let installation = &ok(&by_id)["installation"];
    assert_eq!(installation["account"]["id"], fixture::ORG_ID);
    assert_eq!(installation["permissions"]["issues"], "write");
    assert_eq!(installation["repository_selection"], "selected");
}

#[tokio::test]
async fn a_scope_outside_what_the_token_and_the_installation_hold_is_refused() {
    // Given user access tokens of alice, an owner of acme, and of carol, who holds no role on
    // a repository of the installation on acme
    let server = started().await;
    let scoped_once = ok(&scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG}),
    )
    .await)["token"]
        .as_str()
        .unwrap()
        .to_owned();

    // When the body does not describe a scope the installation can give
    for body in [
        json!({"access_token": ALICE_ACCESS}),
        json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
               "permissions": {"contents": "write"}}),
        json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
               "repositories": [fixture::PRIVATE_REPO]}),
        json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
               "repositories": [fixture::PUBLIC_REPO],
               "repository_ids": [fixture::PUBLIC_REPO_ID]}),
        json!({"access_token": scoped_once, "target": fixture::ORG}),
    ] {
        let answer = scope(&server, &body).await;

        // Then it is invalid
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    // When the target has no installation of the App that the user reaches: an unknown account,
    // an account without the App, and an installation where carol holds no role
    for body in [
        json!({"access_token": ALICE_ACCESS, "target": "absent"}),
        json!({"access_token": ALICE_ACCESS, "target_id": 999_999}),
        json!({"access_token": ALICE_ACCESS, "target": fixture::BOB}),
        json!({"access_token": CAROL_ACCESS, "target": fixture::ORG}),
        json!({"access_token": "ghu_unknown", "target": fixture::ORG}),
    ] {
        let answer = scope(&server, &body).await;

        // Then there is nothing to find
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{body}");
    }

    // When the installation of the target is suspended
    let answer = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::SSO_ORG}),
    )
    .await;

    // Then GitHub refuses it
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_scoped_token_stays_inside_its_installation_and_goes_with_it_on_reset() {
    // Given alice's user access token, which a reset keeps as she is seeded, and an
    // installation of the App on her own account that was made after the seed
    let server = started().await;
    let store = &server.server.services().store;
    store
        .update(|tx| {
            let token = tx.table::<Tokens>().by_value(ALICE_ACCESS).cloned();
            let token = token.unwrap_or_else(|| panic!("the token of alice"));
            tx.table_mut::<Tokens>().replace(Token {
                owner_seeded: true,
                ..(*token).clone()
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("mark the token: {e:?}"));
    let created = server
        .admin(
            Method::POST,
            "installation",
            Some(&json!({"app": fixture::APP_SLUG, "account": fixture::ALICE})),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);

    // When the App scopes the token to that installation
    let answer = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ALICE}),
    )
    .await;
    let scoped = ok(&answer)["token"].as_str().unwrap_or_default().to_owned();

    // Then the scoped token reads an organization of another installation as a token of an
    // App that is not installed there: a membership check redirects to the public members
    let whole = GoGithub::new(&server).with_token(ALICE_ACCESS);
    let narrow = GoGithub::new(&server).with_token(&scoped);
    assert_eq!(
        whole.get("orgs/acme/members/bob").await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        narrow.get("orgs/acme/members/bob").await.status,
        StatusCode::FOUND
    );

    // When the state is reset to the seed, which has no such installation
    let reset = server.admin(Method::POST, "reset", None).await;
    assert_eq!(reset.status, StatusCode::NO_CONTENT);

    // Then the scoped token went with its installation, and alice's own token stays
    assert_eq!(check(&server, &scoped).await.status, StatusCode::NOT_FOUND);
    assert_eq!(check(&server, ALICE_ACCESS).await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_scope_names_only_repositories_that_the_user_reaches() {
    // Given the App on every repository of acme, and carol, who can read only one of its two
    // private repositories
    let server = started().await;
    let created = server
        .admin(
            Method::POST,
            "repository",
            Some(&json!({"owner": fixture::ORG, "name": "third", "visibility": "private"})),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let widened = server
        .admin(
            Method::PATCH,
            &format!("installation/{}", fixture::INSTALLATION_ID),
            Some(&json!({"repository_selection": "all"})),
        )
        .await;
    assert_eq!(widened.status, StatusCode::OK, "{:?}", widened.body);

    // When the App scopes her token to the repository she reads, to the one she does not, and
    // to one that does not exist
    let hers = scope(
        &server,
        &json!({"access_token": CAROL_ACCESS, "target": fixture::ORG,
                "repositories": [fixture::PRIVATE_REPO]}),
    )
    .await;
    let hidden = scope(
        &server,
        &json!({"access_token": CAROL_ACCESS, "target": fixture::ORG,
                "repositories": ["third"]}),
    )
    .await;
    let absent = scope(
        &server,
        &json!({"access_token": CAROL_ACCESS, "target": fixture::ORG,
                "repositories": ["absent"]}),
    )
    .await;

    // Then only the first gives a token, and the hidden one answers with the status of the
    // absent one
    assert_eq!(hers.status, StatusCode::OK, "{:?}", hers.body);
    assert_eq!(hidden.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(absent.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_scope_names_a_private_repository_of_an_sso_organization_only_after_sso() {
    // Given the App active on a private repository of an organization that enforces SSO, and
    // alice, an owner there who has not passed its SSO
    let server = started().await;
    let created = server
        .admin(
            Method::POST,
            "repository",
            Some(&json!({"owner": fixture::SSO_ORG, "name": "vault", "visibility": "private"})),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let active = server
        .admin(
            Method::PATCH,
            &format!("installation/{SSO_INSTALLATION_ID}"),
            Some(&json!({"suspended": false, "repositories": ["vault"]})),
        )
        .await;
    assert_eq!(active.status, StatusCode::OK, "{:?}", active.body);
    let body = json!({"access_token": ALICE_ACCESS, "target": fixture::SSO_ORG,
                      "repositories": ["vault"]});

    // When the App scopes her token to that repository before and after her SSO
    let before = scope(&server, &body).await;
    server
        .server
        .services()
        .store
        .update(|tx| hubdouble_auth::record_sso(tx, fixture::ALICE_ID, fixture::SSO_ORG_ID))
        .unwrap_or_else(|e| panic!("record the SSO: {e:?}"));
    let after = scope(&server, &body).await;

    // Then the repository is out of her reach until the SSO, as an unknown one is
    assert_eq!(before.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(after.status, StatusCode::OK, "{:?}", after.body);
}

#[tokio::test]
async fn a_scope_names_a_private_repository_of_an_sso_organization_for_an_outside_collaborator() {
    // Given the App active on a private repository of an organization that enforces SSO, on
    // which carol, who is no member of that organization, collaborates without SSO
    let server = started().await;
    let created = server
        .admin(
            Method::POST,
            "repository",
            Some(
                &json!({"owner": fixture::SSO_ORG, "name": "vault", "visibility": "private",
                         "collaborators": [{"login": fixture::CAROL, "permission": "read"}]}),
            ),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let active = server
        .admin(
            Method::PATCH,
            &format!("installation/{SSO_INSTALLATION_ID}"),
            Some(&json!({"suspended": false, "repositories": ["vault"]})),
        )
        .await;
    assert_eq!(active.status, StatusCode::OK, "{:?}", active.body);

    // When the App scopes her token to that repository
    let scoped = scope(
        &server,
        &json!({"access_token": CAROL_ACCESS, "target": fixture::SSO_ORG,
                "repositories": ["vault"]}),
    )
    .await;

    // Then it is in her reach, as GitHub's SSO docs say "SSO authentication is not required
    // for outside collaborators"
    assert_eq!(scoped.status, StatusCode::OK, "{:?}", scoped.body);
}

#[tokio::test]
async fn a_scope_takes_an_account_permission_from_the_app() {
    // Given an App that may read the emails of its users, a permission it holds under the name
    // `emails` of GitHub's REST reference, installed on acme with repository permissions only
    let server = started().await;
    let granted = server
        .admin(
            Method::PATCH,
            "app/fixture-app",
            Some(&json!({"permissions": {
                "contents": "write", "issues": "write", "pull_requests": "write",
                "checks": "write", "metadata": "read", "members": "read",
                "emails": "read"
            }})),
        )
        .await;
    assert_eq!(granted.status, StatusCode::OK, "{:?}", granted.body);

    // When the App scopes alice's token with that account permission under the name
    // `email_addresses` of the request schema, and with one that
    // neither the App nor the installation holds
    let emails = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
                "permissions": {"email_addresses": "read"}}),
    )
    .await;
    let beyond = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
                "permissions": {"followers": "read"}}),
    )
    .await;

    // Then the first gives a token that reads her emails and nothing of the repositories, and
    // the second is refused
    assert_eq!(
        ok(&emails)["installation"]["permissions"],
        json!({"email_addresses": "read", "metadata": "read"})
    );
    let other_name = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
                "permissions": {"emails": "read"}}),
    )
    .await;
    assert_eq!(
        ok(&other_name)["installation"]["permissions"],
        json!({"email_addresses": "read", "metadata": "read"})
    );
    let scoped = ok(&emails)["token"].as_str().unwrap_or_default().to_owned();
    let narrow = GoGithub::new(&server).with_token(&scoped);
    assert_eq!(narrow.get("user/emails").await.status, StatusCode::OK);
    assert_eq!(
        narrow.get("repos/acme/public/issues").await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(beyond.status, StatusCode::UNPROCESSABLE_ENTITY);

    // When the installation holds an older, lower level of an account permission than the App
    // holds now, and the scope asks for the App's level
    let store = &server.server.services().store;
    store
        .update(|tx| {
            let installation = tx
                .table::<hubdouble_store::Installations>()
                .get(fixture::INSTALLATION_ID)
                .cloned();
            let installation = installation.unwrap_or_else(|| panic!("the installation"));
            let mut permissions = installation.permissions.clone();
            permissions.insert("starring".to_owned(), hubdouble_model::Access::Read);
            tx.table_mut::<hubdouble_store::Installations>().replace(
                hubdouble_model::Installation {
                    permissions,
                    ..(*installation).clone()
                },
            )?;
            let app = tx
                .table::<hubdouble_store::Apps>()
                .get(fixture::APP_ID)
                .cloned();
            let app = app.unwrap_or_else(|| panic!("the App"));
            let mut permissions = app.permissions.clone();
            permissions.insert("starring".to_owned(), hubdouble_model::Access::Write);
            tx.table_mut::<hubdouble_store::Apps>()
                .replace(hubdouble_model::App {
                    permissions,
                    ..(*app).clone()
                })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("change the permissions: {e:?}"));
    let raised = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
                "permissions": {"starring": "write"}}),
    )
    .await;

    // Then the App's level counts, as the user grants an account permission to the App
    assert_eq!(raised.status, StatusCode::OK, "{:?}", raised.body);
}

#[tokio::test]
async fn a_scoped_token_shows_no_permission_that_its_app_gave_up() {
    // Given alice's token scoped to acme with the installation's permissions
    let server = started().await;
    let scoped = ok(&scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG}),
    )
    .await)["token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert_eq!(
        ok(&check(&server, &scoped).await)["installation"]["permissions"]["issues"],
        "write"
    );

    // When the App's registration drops the issues permission
    let changed = server
        .admin(
            Method::PATCH,
            "app/fixture-app",
            Some(&json!({"permissions": {
                "contents": "write", "pull_requests": "write", "checks": "write",
                "metadata": "read"
            }})),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);

    // Then a check of the token, and the token that a reset gives, no longer list it
    let checked = ok(&check(&server, &scoped).await);
    assert_eq!(checked["installation"]["permissions"].get("issues"), None);
    assert_eq!(checked["installation"]["permissions"]["metadata"], "read");
    let reset = as_app(
        &server,
        Method::PATCH,
        "token",
        &json!({"access_token": scoped}),
    )
    .await;
    assert_eq!(
        ok(&reset)["installation"]["permissions"].get("issues"),
        None
    );
}

async fn patch_installation(server: &TestServer, body: &Value) {
    let path = format!("installation/{}", fixture::INSTALLATION_ID);
    let answer = server.admin(Method::PATCH, &path, Some(body)).await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
}

#[tokio::test]
async fn a_scoped_token_follows_its_installation_as_it_changes() {
    // Given alice's token scoped to acme, whose installation may write issues
    let server = started().await;
    let scoped = ok(&scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG}),
    )
    .await)["token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();

    // When the installation alone is lowered to read issues
    patch_installation(
        &server,
        &json!({"permissions": {"contents": "read", "issues": "read", "metadata": "read",
                                "pull_requests": "read"}}),
    )
    .await;

    // Then a check of the token, and the token that a reset gives, show the lower level
    let checked = ok(&check(&server, &scoped).await);
    assert_eq!(checked["installation"]["permissions"]["issues"], "read");
    let reset = as_app(
        &server,
        Method::PATCH,
        "token",
        &json!({"access_token": scoped}),
    )
    .await;
    let reset = ok(&reset);
    assert_eq!(reset["installation"]["permissions"]["issues"], "read");
    let fresh = reset["token"].as_str().unwrap_or_default().to_owned();
    let narrow = GoGithub::new(&server).with_token(&fresh);

    // When the installation is suspended
    patch_installation(&server, &json!({"suspended": true})).await;

    // Then the token still lists it, with its suspension, as the list shows a suspended one
    let listed = ok(&narrow.get("user/installations").await);
    assert_eq!(listed["total_count"], 1);
    assert_eq!(
        listed["installations"][0]["suspended_at"],
        "2026-01-01T00:00:00Z"
    );
}

#[tokio::test]
async fn a_scoped_token_sees_no_installation_that_dropped_its_repositories() {
    // Given the installation on acme with both repositories, and alice's token scoped to the
    // public one
    let server = started().await;
    patch_installation(&server, &json!({"repositories": ["public", "private"]})).await;
    let scoped = ok(&scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
                "repositories": [fixture::PUBLIC_REPO]}),
    )
    .await)["token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let narrow = GoGithub::new(&server).with_token(&scoped);

    // When the installation drops the public repository
    patch_installation(&server, &json!({"repositories": ["private"]})).await;

    // Then the token reaches nothing there: the installation leaves its list, and its
    // repositories answer 404
    let listed = ok(&narrow.get("user/installations").await);
    assert_eq!(listed["total_count"], 0);
    let path = format!(
        "user/installations/{}/repositories",
        fixture::INSTALLATION_ID
    );
    assert_eq!(narrow.get(&path).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_scoped_token_shows_an_account_permission_at_the_apps_current_level() {
    // Given an App that may write the profiles of its users, and alice's token scoped with it
    let server = started().await;
    let granted = server
        .admin(
            Method::PATCH,
            "app/fixture-app",
            Some(&json!({"permissions": {
                "contents": "write", "issues": "write", "pull_requests": "write",
                "checks": "write", "metadata": "read", "profile": "write"
            }})),
        )
        .await;
    assert_eq!(granted.status, StatusCode::OK, "{:?}", granted.body);
    let scoped = ok(&scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
                "permissions": {"profile": "write"}}),
    )
    .await)["token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();

    // When the App's registration loses the permission without the admin update, as a reset
    // to the seed restores a registration
    server
        .server
        .services()
        .store
        .update(|tx| {
            let app = tx
                .table::<hubdouble_store::Apps>()
                .get(fixture::APP_ID)
                .cloned();
            let app = app.unwrap_or_else(|| panic!("the App"));
            let mut permissions = app.permissions.clone();
            permissions.remove("profile");
            tx.table_mut::<hubdouble_store::Apps>()
                .replace(hubdouble_model::App {
                    permissions,
                    ..(*app).clone()
                })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("change the App: {e:?}"));

    // Then a check of the token, and the token that a reset gives, no longer list it
    let checked = ok(&check(&server, &scoped).await);
    assert_eq!(checked["installation"]["permissions"].get("profile"), None);
    let reset = as_app(
        &server,
        Method::PATCH,
        "token",
        &json!({"access_token": scoped}),
    )
    .await;
    assert_eq!(
        ok(&reset)["installation"]["permissions"].get("profile"),
        None
    );
}

#[tokio::test]
async fn a_scope_names_only_repositories_on_which_the_user_holds_a_role() {
    // Given the installation on acme with both repositories, and carol, who holds a role on the
    // private one only
    let server = started().await;
    patch_installation(&server, &json!({"repositories": ["public", "private"]})).await;

    // When the App scopes her token to each repository
    let public = scope(
        &server,
        &json!({"access_token": CAROL_ACCESS, "target": fixture::ORG,
                "repositories": [fixture::PUBLIC_REPO]}),
    )
    .await;
    let private = scope(
        &server,
        &json!({"access_token": CAROL_ACCESS, "target": fixture::ORG,
                "repositories": [fixture::PRIVATE_REPO]}),
    )
    .await;

    // Then only the repository she holds a role on gives a token, and that token sees its
    // installation
    assert_eq!(public.status, StatusCode::UNPROCESSABLE_ENTITY);
    let token = ok(&private)["token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let listed = ok(&GoGithub::new(&server)
        .with_token(&token)
        .get("user/installations")
        .await);
    assert_eq!(listed["total_count"], 1);
}

#[tokio::test]
async fn a_scope_names_a_public_repository_of_an_sso_organization_before_sso() {
    // Given the App active on a public repository of an organization that enforces SSO, and
    // alice, an owner there who has not passed its SSO
    let server = started().await;
    let created = server
        .admin(
            Method::POST,
            "repository",
            Some(&json!({"owner": fixture::SSO_ORG, "name": "open", "visibility": "public"})),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let active = server
        .admin(
            Method::PATCH,
            &format!("installation/{SSO_INSTALLATION_ID}"),
            Some(&json!({"suspended": false, "repositories": ["open"]})),
        )
        .await;
    assert_eq!(active.status, StatusCode::OK, "{:?}", active.body);

    // When the App scopes her token to that repository
    let answer = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::SSO_ORG,
                "repositories": ["open"]}),
    )
    .await;

    // Then a public repository needs no SSO, as the views of her installations show it
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
}

#[tokio::test]
async fn a_scoped_token_stars_only_inside_its_scope_and_with_its_own_permission() {
    // Given an App that may write the stars of its users, on both repositories of acme, and
    // alice's whole token
    let server = started().await;
    let granted = server
        .admin(
            Method::PATCH,
            "app/fixture-app",
            Some(&json!({"permissions": {
                "contents": "write", "issues": "write", "pull_requests": "write",
                "checks": "write", "metadata": "read", "starring": "write"
            }})),
        )
        .await;
    assert_eq!(granted.status, StatusCode::OK, "{:?}", granted.body);
    patch_installation(&server, &json!({"repositories": ["public", "private"]})).await;
    let whole = GoGithub::new(&server).with_token(ALICE_ACCESS);
    let starred = whole.call(Method::PUT, "user/starred/acme/private").await;
    assert_eq!(starred.status, StatusCode::NO_CONTENT);

    // When her token is scoped to the private repository with the permission, and another one
    // to both repositories without it
    let token = |body: Value| {
        let server = &server;
        async move {
            ok(&scope(server, &body).await)["token"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        }
    };
    let narrow = token(json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
                              "repositories": [fixture::PRIVATE_REPO],
                              "permissions": {"starring": "write"}}))
    .await;
    let bare = token(json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
                            "permissions": {"metadata": "read"}}))
    .await;
    let outside = GoGithub::new(&server)
        .with_token(&narrow)
        .call(Method::PUT, "user/starred/acme/public")
        .await;
    let inside = GoGithub::new(&server)
        .with_token(&narrow)
        .call(Method::PUT, "user/starred/acme/private")
        .await;
    let names = |listed: &Value| -> Vec<String> {
        listed.as_array().map_or_default(|all| {
            all.iter()
                .filter_map(|r| r["full_name"].as_str().map(str::to_owned))
                .collect()
        })
    };
    let of_narrow = names(&ok(&GoGithub::new(&server)
        .with_token(&narrow)
        .get("user/starred")
        .await));
    let of_bare = names(&ok(&GoGithub::new(&server)
        .with_token(&bare)
        .get("user/starred")
        .await));

    // Then the first stars inside its scope and lists the private star, but stars no public
    // repository outside its scope, and the second lists no private star, as it holds no
    // starring permission
    assert_eq!(inside.status, StatusCode::NO_CONTENT);
    assert_eq!(outside.status, StatusCode::FORBIDDEN);
    assert!(
        of_narrow.iter().any(|n| n == "acme/private"),
        "{of_narrow:?}"
    );
    assert!(!of_bare.iter().any(|n| n == "acme/private"), "{of_bare:?}");
}

#[tokio::test]
async fn a_scoped_token_without_permissions_keeps_the_apps_watching_grant() {
    // Given an App that may write what its users watch, an installation that does not name the
    // permission, and alice watching the private repository of acme
    let server = started().await;
    let granted = server
        .admin(
            Method::PATCH,
            "app/fixture-app",
            Some(&json!({"permissions": {
                "contents": "write", "issues": "write", "pull_requests": "write",
                "checks": "write", "metadata": "read", "watching": "write"
            }})),
        )
        .await;
    assert_eq!(granted.status, StatusCode::OK, "{:?}", granted.body);
    patch_installation(&server, &json!({"repositories": ["public", "private"]})).await;
    let watched = GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .call_json(
            Method::PUT,
            "repos/acme/private/subscription",
            &json!({"subscribed": true}),
        )
        .await;
    assert_eq!(watched.status, StatusCode::OK, "{:?}", watched.body);

    // When her token is scoped to the private repository without permissions
    let scoped = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
                "repositories": [fixture::PRIVATE_REPO]}),
    )
    .await;
    let body = ok(&scoped);
    let token = body["token"].as_str().unwrap_or_default();
    let listed = ok(&GoGithub::new(&server)
        .with_token(token)
        .get("user/subscriptions")
        .await);

    // Then the token holds the App's watching grant and lists the private repository
    assert_eq!(
        body["installation"]["permissions"]["watching"], "write",
        "{body:?}"
    );
    let names: Vec<&str> = listed
        .as_array()
        .map_or_default(|all| all.iter().filter_map(|r| r["full_name"].as_str()).collect());
    assert!(names.contains(&"acme/private"), "{names:?}");
}

#[tokio::test]
async fn a_token_scoped_to_an_organization_creates_no_repository_for_its_user() {
    // Given an App that may administer repositories, installed with that permission on acme and
    // on alice's own account, and her token scoped to acme
    let server = started().await;
    let granted = server
        .admin(
            Method::PATCH,
            "app/fixture-app",
            Some(&json!({"permissions": {
                "contents": "write", "issues": "write", "pull_requests": "write",
                "checks": "write", "metadata": "read", "administration": "write"
            }})),
        )
        .await;
    assert_eq!(granted.status, StatusCode::OK, "{:?}", granted.body);
    patch_installation(
        &server,
        &json!({"permissions": {"administration": "write", "metadata": "read"}}),
    )
    .await;
    let created = server
        .admin(
            Method::POST,
            "installation",
            Some(&json!({"app": fixture::APP_SLUG, "account": fixture::ALICE})),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let scoped = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG}),
    )
    .await;
    let scoped = ok(&scoped)["token"].as_str().unwrap_or_default().to_owned();

    // When the scoped token and her whole token each create a repository for her
    let narrow = GoGithub::new(&server)
        .with_token(&scoped)
        .post("user/repos", &json!({"name": "narrow"}))
        .await;
    let whole = GoGithub::new(&server)
        .with_token(ALICE_ACCESS)
        .post("user/repos", &json!({"name": "whole"}))
        .await;

    // Then only the whole token reaches the installation on her account
    assert_eq!(narrow.status, StatusCode::FORBIDDEN, "{:?}", narrow.body);
    assert_eq!(whole.status, StatusCode::CREATED, "{:?}", whole.body);
}

#[tokio::test]
async fn a_scoped_token_lists_only_its_repositories_among_the_users_repositories() {
    // Given an installation on both repositories of acme, and alice's token scoped to the
    // private one
    let server = started().await;
    patch_installation(&server, &json!({"repositories": ["public", "private"]})).await;
    let scoped = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
                "repositories": [fixture::PRIVATE_REPO]}),
    )
    .await;
    let scoped = ok(&scoped)["token"].as_str().unwrap_or_default().to_owned();

    // When her whole token and the scoped one list her repositories
    let names = |listed: &Value| -> Vec<String> {
        listed.as_array().map_or_default(|all| {
            all.iter()
                .filter_map(|r| r["full_name"].as_str().map(str::to_owned))
                .collect()
        })
    };
    let whole = names(&ok(&GoGithub::new(&server)
        .with_token(ALICE_ACCESS)
        .get("user/repos")
        .await));
    let narrow = names(&ok(&GoGithub::new(&server)
        .with_token(&scoped)
        .get("user/repos")
        .await));

    // Then the whole token lists both, and the scoped one only the repository of its scope
    assert!(whole.iter().any(|n| n == "acme/public"), "{whole:?}");
    assert!(whole.iter().any(|n| n == "acme/private"), "{whole:?}");
    assert_eq!(narrow, ["acme/private"]);
}

#[tokio::test]
async fn a_scoped_token_lists_no_repository_of_another_installation_of_its_app() {
    // Given a repository of alice's own, an installation of the App on her account as well as
    // on acme, and her token scoped to acme without naming repositories
    let server = started().await;
    let own = GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .post("user/repos", &json!({"name": "own"}))
        .await;
    assert_eq!(own.status, StatusCode::CREATED, "{:?}", own.body);
    let created = server
        .admin(
            Method::POST,
            "installation",
            Some(&json!({"app": fixture::APP_SLUG, "account": fixture::ALICE})),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let scoped = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG}),
    )
    .await;
    let scoped = ok(&scoped)["token"].as_str().unwrap_or_default().to_owned();

    // When her whole token and the scoped one list her repositories
    let names = |listed: &Value| -> Vec<String> {
        listed.as_array().map_or_default(|all| {
            all.iter()
                .filter_map(|r| r["full_name"].as_str().map(str::to_owned))
                .collect()
        })
    };
    let whole = names(&ok(&GoGithub::new(&server)
        .with_token(ALICE_ACCESS)
        .get("user/repos")
        .await));
    let narrow = names(&ok(&GoGithub::new(&server)
        .with_token(&scoped)
        .get("user/repos")
        .await));

    // Then only the whole token lists her own repository, as the scoped one reaches only the
    // installation on acme
    assert!(whole.iter().any(|n| n == "alice/own"), "{whole:?}");
    assert!(!narrow.iter().any(|n| n == "alice/own"), "{narrow:?}");
    assert!(narrow.iter().any(|n| n.starts_with("acme/")), "{narrow:?}");
}

#[tokio::test]
async fn a_scoped_token_lists_no_membership_outside_its_installation() {
    // Given alice, a member of acme, an installation of the App on her own account as well as
    // on acme, and her token scoped to her own account
    let server = started().await;
    let created = server
        .admin(
            Method::POST,
            "installation",
            Some(&json!({"app": fixture::APP_SLUG, "account": fixture::ALICE})),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let scoped = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ALICE}),
    )
    .await;
    let scoped = ok(&scoped)["token"].as_str().unwrap_or_default().to_owned();

    // When her whole token and the scoped one list her organization memberships
    let orgs = |listed: &Value| -> Vec<String> {
        listed.as_array().map_or_default(|all| {
            all.iter()
                .filter_map(|m| m["organization"]["login"].as_str().map(str::to_owned))
                .collect()
        })
    };
    let whole = orgs(&ok(&GoGithub::new(&server)
        .with_token(ALICE_ACCESS)
        .get("user/memberships/orgs")
        .await));
    let narrow = orgs(&ok(&GoGithub::new(&server)
        .with_token(&scoped)
        .get("user/memberships/orgs")
        .await));

    // Then only the whole token lists her membership of acme, as the scoped one reaches only
    // the installation on her own account
    assert!(whole.iter().any(|o| o == fixture::ORG), "{whole:?}");
    assert!(!narrow.iter().any(|o| o == fixture::ORG), "{narrow:?}");
}

#[tokio::test]
async fn a_scoped_token_keeps_the_apps_key_and_block_grants_under_either_name() {
    // Given an App that may read the keys, the blocks and the interaction limits of its users,
    // the first two under the names of GitHub's REST reference, and the organization events,
    // which acme's installation does not hold
    let server = started().await;
    let granted = server
        .admin(
            Method::PATCH,
            "app/fixture-app",
            Some(&json!({"permissions": {
                "contents": "write", "issues": "write", "pull_requests": "write",
                "checks": "write", "metadata": "read", "keys": "read", "blocking": "read",
                "interaction_limits": "read", "organization_events": "read"
            }})),
        )
        .await;
    assert_eq!(granted.status, StatusCode::OK, "{:?}", granted.body);

    // When alice's token is scoped to acme without permissions, again with the key
    // permission under the name of the permission schema, and again with the interaction
    // limits
    let whole = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG}),
    )
    .await;
    let schema_name = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
                "permissions": {"git_ssh_keys": "read"}}),
    )
    .await;
    let limits = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::ORG,
                "permissions": {"interaction_limits": "read"}}),
    )
    .await;
    let whole = ok(&whole);
    let token = whole["token"].as_str().unwrap_or_default();
    let narrow = GoGithub::new(&server).with_token(token);
    let keys = narrow.get("user/keys").await;
    let blocks = narrow.get("user/blocks").await;

    // Then the first holds every grant of the App on the user's own account, under the names
    // of the permission schema, and not the organization events, which an organization's
    // installation grants, and it reads the keys and the blocks; the second is given, as both
    // names name one permission, and the third is given from the App's grant, as no
    // installation holds it
    let permissions = &whole["installation"]["permissions"];
    assert_eq!(permissions["git_ssh_keys"], "read", "{permissions:?}");
    assert_eq!(permissions.get("keys"), None, "{permissions:?}");
    assert_eq!(permissions["blocking"], "read", "{permissions:?}");
    assert_eq!(permissions["interaction_limits"], "read", "{permissions:?}");
    assert_eq!(
        permissions.get("organization_events"),
        None,
        "{permissions:?}"
    );
    assert_eq!(keys.status, StatusCode::OK, "{:?}", keys.body);
    assert_eq!(blocks.status, StatusCode::OK, "{:?}", blocks.body);
    assert_eq!(schema_name.status, StatusCode::OK, "{:?}", schema_name.body);
    assert_eq!(limits.status, StatusCode::OK, "{:?}", limits.body);
}

#[tokio::test]
async fn the_issue_list_names_sso_only_where_a_scoped_token_could_read_the_issues() {
    // Given a private repository of the organization that enforces SSO, whose installation
    // of the App may read issues, and alice, who has not passed its SSO
    let server = setup()
        .entry(
            json!({"kind": "repository", "id": 3901, "owner": fixture::SSO_ORG,
                      "name": "sealed", "visibility": "private", "has_issues": true}),
        )
        .start()
        .await;
    insert(
        &server,
        ALICE_ACCESS,
        TokenKind::User,
        fixture::APP_ID,
        fixture::ALICE_ID,
    );
    server
        .server
        .services()
        .store
        .update(|tx| {
            let held = tx
                .table::<hubdouble_store::Installations>()
                .get(SSO_INSTALLATION_ID);
            let held = held
                .cloned()
                .unwrap_or_else(|| panic!("the SSO installation"));
            tx.table_mut::<hubdouble_store::Installations>().replace(
                hubdouble_model::Installation {
                    suspended_at: None,
                    suspended_by: None,
                    permissions: BTreeMap::from([
                        ("issues".to_owned(), hubdouble_model::Access::Read),
                        ("metadata".to_owned(), hubdouble_model::Access::Read),
                    ]),
                    ..(*held).clone()
                },
            )?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("open the SSO installation: {e:?}"));
    let scoped = scope(
        &server,
        &json!({"access_token": ALICE_ACCESS, "target": fixture::SSO_ORG,
                "permissions": {"metadata": "read"}}),
    )
    .await;
    let scoped = ok(&scoped)["token"].as_str().unwrap_or_default().to_owned();

    // When her whole token and the scoped one, which holds no issues permission, list issues
    let whole = GoGithub::new(&server)
        .with_token(ALICE_ACCESS)
        .get("issues?filter=all")
        .await;
    let narrow = GoGithub::new(&server)
        .with_token(&scoped)
        .get("issues?filter=all")
        .await;

    // Then only the whole token is told that SSO withholds the organization, as the scoped
    // one could not read its issues after SSO either
    let sso = fixture::SSO_ORG_ID.to_string();
    assert_eq!(whole.status, StatusCode::OK, "{:?}", whole.body);
    assert!(
        whole.header("x-github-sso").contains(&sso),
        "{:?}",
        whole.header("x-github-sso")
    );
    assert_eq!(narrow.status, StatusCode::OK, "{:?}", narrow.body);
    assert!(
        !narrow.header("x-github-sso").contains(&sso),
        "{:?}",
        narrow.header("x-github-sso")
    );
}
