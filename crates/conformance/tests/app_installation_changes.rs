use std::collections::BTreeMap;

use http::{Method, StatusCode};
use hubdouble_model::{Clock, Token, TokenKind};
use hubdouble_store::{Installations, Tokens};
use hubdouble_testkit::{Answer, Builder, GoGithub, TestServer, fixture, validate};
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
const SSO_INSTALLATION_ID: i64 = 5002;
const OTHER_INSTALLATION_ID: i64 = 5003;
const ALICE_INSTALLATION_ID: i64 = 5004;
const VAULT_REPO_ID: i64 = 3003;
const ATTIC_REPO_ID: i64 = 3004;
const ALICE_REPO_ID: i64 = 3005;
const BOB_REPO_ID: i64 = 3006;
const ALICE_USER_TOKEN: &str = "ghu_a11ce000000000000000000000000000000";
const CAROL_USER_TOKEN: &str = "ghu_ca401000000000000000000000000000000";
const OTHER_APP_USER_TOKEN: &str = "ghu_07he4000000000000000000000000000000";

fn setup() -> Builder {
    TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(json!({
            "kind": "repository", "id": VAULT_REPO_ID, "owner": fixture::SSO_ORG, "name": "vault",
            "visibility": "private"
        }))
        .entry(json!({
            "kind": "repository", "id": BOB_REPO_ID, "owner": fixture::BOB, "name": "secret",
            "visibility": "private"
        }))
        .entry(json!({
            "kind": "repository", "id": ALICE_REPO_ID, "owner": fixture::ALICE, "name": "notes",
            "visibility": "public"
        }))
        .entry(json!({
            "kind": "repository", "id": ATTIC_REPO_ID, "owner": fixture::ORG, "name": "attic",
            "visibility": "private", "archived": true
        }))
        .entry(json!({
            "kind": "app", "id": OTHER_APP_ID, "slug": "other-app", "owner": fixture::ALICE,
            "public_key": fixture::APP_PUBLIC_KEY
        }))
        .entry(json!({
            "kind": "installation", "id": SSO_INSTALLATION_ID, "app": fixture::APP_SLUG,
            "account": fixture::SSO_ORG, "repository_selection": "all"
        }))
        .entry(json!({
            "kind": "installation", "id": OTHER_INSTALLATION_ID, "app": "other-app",
            "account": fixture::ORG
        }))
        .entry(json!({
            "kind": "installation", "id": ALICE_INSTALLATION_ID, "app": fixture::APP_SLUG,
            "account": fixture::ALICE
        }))
}

fn app(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(JWT)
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

fn ok(answer: &Answer) -> Value {
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    answer.json()
}

async fn events(server: &TestServer) -> Vec<Value> {
    server
        .deliveries_in_queue_order()
        .await
        .iter()
        .map(|delivery| {
            assert!(delivery.signed_with(fixture::WEBHOOK_SECRET));
            let payload = delivery.json();
            let name = delivery.header("X-GitHub-Event").to_owned();
            let action = payload["action"].as_str().map(str::to_owned);
            validate::webhook_payload(&name, action.as_deref(), &payload)
                .unwrap_or_else(|errors| panic!("{name}: {errors:?}"));
            json!({"event": name, "payload": payload})
        })
        .collect()
}

async fn event(server: &TestServer, name: &str, action: &str) -> Value {
    let events = events(server).await;
    let [event] = &events[..] else {
        panic!("expected one {name} event, got {events:?}");
    };
    assert_eq!(event["event"], name);
    assert_eq!(event["payload"]["action"], action);
    event["payload"].clone()
}

fn pass_sso(server: &TestServer) {
    server
        .server
        .services()
        .store
        .update(|tx| hubdouble_auth::record_sso(tx, fixture::ALICE_ID, fixture::SSO_ORG_ID))
        .unwrap_or_else(|e| panic!("record the SSO: {e:?}"));
}

async fn patch_installation(server: &TestServer, id: i64, body: &Value) {
    let answer = server
        .admin(Method::PATCH, &format!("installation/{id}"), Some(body))
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    server.deliveries_in_queue_order().await;
}

#[tokio::test]
async fn an_app_reads_suspends_and_unsuspends_only_its_own_installation() {
    // Given the fixture App with an installation and a token of it, and another App
    let server = setup().start().await;
    let app = app(&server);
    let other = GoGithub::new(&server).with_token(OTHER_JWT);
    let path = format!("app/installations/{}", fixture::INSTALLATION_ID);
    let suspended = format!("{path}/suspended");
    let minted = app.post(&format!("{path}/access_tokens"), &json!({})).await;
    let token = minted.json()["token"].as_str().unwrap().to_owned();
    let installation = GoGithub::new(&server).with_token(&token);

    // When the App reads the installation by its ID
    let read = ok(&app.get(&path).await);

    // Then it is the installation that the organization route gives
    assert_eq!(read["id"], fixture::INSTALLATION_ID);
    assert_eq!(read["account"]["login"], fixture::ORG);
    assert_eq!(read["suspended_at"], Value::Null);
    assert_eq!(read, ok(&app.get("orgs/acme/installation").await));

    // When the App suspends it
    let answer = app.call(Method::PUT, &suspended).await;

    // Then the installation is suspended by the App, its token is refused, and the App is told
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let payload = event(&server, "installation", "suspend").await;
    assert_eq!(payload["installation"]["id"], fixture::INSTALLATION_ID);
    assert_eq!(payload.get("repositories"), None);
    let read = ok(&app.get(&path).await);
    assert_eq!(read["suspended_at"], "2026-01-01T00:00:00Z");
    assert_eq!(read["suspended_by"]["login"], "fixture-app[bot]");
    assert_eq!(
        installation.get("installation/repositories").await.status,
        StatusCode::FORBIDDEN
    );

    // When the App suspends it again
    let answer = app.call(Method::PUT, &suspended).await;

    // Then nothing changes and no event is sent
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(events(&server).await, Vec::<Value>::new());

    // When the App removes the suspension
    let answer = app.call(Method::DELETE, &suspended).await;

    // Then the token works again
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let payload = event(&server, "installation", "unsuspend").await;
    assert_eq!(payload["installation"]["suspended_at"], Value::Null);
    assert_eq!(payload.get("repositories"), None);
    assert_eq!(
        installation.get("installation/repositories").await.status,
        StatusCode::OK
    );

    // When another App, or nobody, names the installation
    // Then the other App finds nothing, and an anonymous caller is asked for a JWT
    for (method, path) in [
        (Method::GET, &path),
        (Method::PUT, &suspended),
        (Method::DELETE, &suspended),
        (Method::DELETE, &path),
    ] {
        let answer = other.call(method.clone(), path).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method} {path}");
        let answer = GoGithub::new(&server).call(method.clone(), path).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
    assert_eq!(events(&server).await, Vec::<Value>::new());
}

#[tokio::test]
async fn deleting_an_installation_leaves_no_row_of_it_and_tells_only_its_app() {
    // Given an installation with an installation token and a user token scoped to it
    let server = setup().start().await;
    let app = app(&server);
    let path = format!("app/installations/{}", fixture::INSTALLATION_ID);
    let minted = app.post(&format!("{path}/access_tokens"), &json!({})).await;
    let token = minted.json()["token"].as_str().unwrap().to_owned();
    let installation = GoGithub::new(&server).with_token(&token);
    user_token(
        &server,
        ALICE_USER_TOKEN,
        fixture::APP_ID,
        fixture::ALICE_ID,
    );
    let store = &server.server.services().store;
    store
        .update(|tx| {
            let scoped = tx.table::<Tokens>().by_value(ALICE_USER_TOKEN).cloned();
            let scoped = scoped.expect("the user token");
            tx.table_mut::<Tokens>().replace(Token {
                installation_id: Some(fixture::INSTALLATION_ID),
                ..(*scoped).clone()
            })?;
            Ok(())
        })
        .unwrap();

    // When the App deletes the installation
    let answer = app.call(Method::DELETE, &path).await;

    // Then the App gets the event with the installation and its repositories as they were
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let payload = event(&server, "installation", "deleted").await;
    assert_eq!(payload["installation"]["id"], fixture::INSTALLATION_ID);
    assert_eq!(payload["repositories"][0]["full_name"], "acme/public");

    // Then the store holds no row of the installation: not itself, and none of its tokens
    let rows = store
        .view(|tx| {
            let installation = tx
                .table::<Installations>()
                .get(fixture::INSTALLATION_ID)
                .is_some();
            let tokens = tx
                .table::<Tokens>()
                .iter()
                .filter(|t| t.installation_id == Some(fixture::INSTALLATION_ID))
                .count();
            Ok((installation, tokens))
        })
        .unwrap();
    assert_eq!(rows, (false, 0));

    // Then every route answers as for an installation that never was, and its tokens are refused
    for path in [path.as_str(), "orgs/acme/installation"] {
        assert_eq!(app.get(path).await.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(
        app.call(Method::DELETE, &path).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        installation.get("installation/repositories").await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        GoGithub::new(&server)
            .with_token(ALICE_USER_TOKEN)
            .get("user/installations")
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    // Then the other installations of the App and of the account stay
    let left = ok(&app.get("app/installations").await);
    let ids: Vec<i64> = left
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["id"].as_i64())
        .collect();
    assert_eq!(ids, [SSO_INSTALLATION_ID, ALICE_INSTALLATION_ID]);
    let other = GoGithub::new(&server).with_token(OTHER_JWT);
    assert_eq!(
        ok(&other.get("orgs/acme/installation").await)["id"],
        OTHER_INSTALLATION_ID
    );
}

#[tokio::test]
async fn the_user_installation_route_finds_a_user_and_an_organization() {
    // Given the App installed on a user and on an organization
    let server = setup().start().await;
    let app = app(&server);

    // When the App asks for the installation of each by login
    let user = ok(&app.get("users/alice/installation").await);
    let org = ok(&app.get("users/acme/installation").await);

    // Then both answer, as the route works for users and organizations
    assert_eq!(user["id"], ALICE_INSTALLATION_ID);
    assert_eq!(user["target_type"], "User");
    assert_eq!(org["id"], fixture::INSTALLATION_ID);
    assert_eq!(org["target_type"], "Organization");

    // When the account has no installation of the App, is a bot, or does not exist
    for login in ["bob", "fixture-app%5Bbot%5D", "absent"] {
        let answer = app.get(&format!("users/{login}/installation")).await;

        // Then there is nothing to find
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{login}");
    }

    // When the caller has no JWT
    let answer = GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .get("users/alice/installation")
        .await;

    // Then GitHub asks for one
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_user_token_lists_the_installations_of_its_app_that_the_user_reaches() {
    // Given user tokens of the fixture App for alice, who owns both organizations and has her
    // own installation, and for carol, who can read only acme's private repository
    let server = setup().start().await;
    let alice = user_token(
        &server,
        ALICE_USER_TOKEN,
        fixture::APP_ID,
        fixture::ALICE_ID,
    );
    let carol = user_token(
        &server,
        CAROL_USER_TOKEN,
        fixture::APP_ID,
        fixture::CAROL_ID,
    );
    let outsider = user_token(
        &server,
        OTHER_APP_USER_TOKEN,
        OTHER_APP_ID,
        fixture::ALICE_ID,
    );

    // When each lists the installations
    let hers = ok(&alice.get("user/installations").await);
    let none = ok(&carol.get("user/installations").await);
    let others = ok(&outsider.get("user/installations").await);

    // Then alice sees the three installations of the App, carol none, since the installation
    // on acme does not hold the repository she can read, and the other App's token only its own
    let ids = |page: &Value| -> Vec<i64> {
        let installations = page["installations"].as_array().unwrap();
        installations
            .iter()
            .filter_map(|i| i["id"].as_i64())
            .collect()
    };
    assert_eq!(hers["total_count"], 3);
    assert_eq!(
        ids(&hers),
        [
            fixture::INSTALLATION_ID,
            SSO_INSTALLATION_ID,
            ALICE_INSTALLATION_ID
        ]
    );
    assert_eq!(none, json!({"total_count": 0, "installations": []}));
    assert_eq!(ids(&others), [OTHER_INSTALLATION_ID]);

    // When the installation on acme gets the private repository
    patch_installation(
        &server,
        fixture::INSTALLATION_ID,
        &json!({"repositories": ["public", "private"]}),
    )
    .await;

    // Then carol sees it
    let now = ok(&carol.get("user/installations").await);
    assert_eq!(ids(&now), [fixture::INSTALLATION_ID]);

    // When alice reads one installation per page
    let first = alice.get("user/installations?per_page=1").await;

    // Then the count is of all, and the next page follows
    assert_eq!(ok(&first)["total_count"], 3);
    assert_eq!(ids(&ok(&first)), [fixture::INSTALLATION_ID]);
    assert!(
        first
            .header("link")
            .contains("user/installations?per_page=1&page=2>; rel=\"next\""),
        "{}",
        first.header("link")
    );

    // When a classic token lists the installations
    let classic = GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .get("user/installations")
        .await;

    // Then GitHub refuses it, as live `gh api user/installations` with an OAuth App token
    // answers, with an empty list of accepted scopes
    assert_eq!(classic.status, StatusCode::FORBIDDEN);
    assert!(classic.headers.contains_key("x-accepted-oauth-scopes"));
    assert_eq!(classic.header("x-accepted-oauth-scopes"), "");
    assert_eq!(
        classic.json()["documentation_url"],
        "https://docs.github.com/rest/apps/installations#list-app-installations-accessible-to-the-user-access-token"
    );
}

#[tokio::test]
async fn a_user_token_lists_the_repositories_of_an_installation_with_the_users_role() {
    // Given the installation on acme with both repositories, and user tokens for alice, an
    // owner of acme, and for carol, who can read the private repository
    let server = setup().start().await;
    patch_installation(
        &server,
        fixture::INSTALLATION_ID,
        &json!({"repositories": ["public", "private"]}),
    )
    .await;
    let alice = user_token(
        &server,
        ALICE_USER_TOKEN,
        fixture::APP_ID,
        fixture::ALICE_ID,
    );
    let carol = user_token(
        &server,
        CAROL_USER_TOKEN,
        fixture::APP_ID,
        fixture::CAROL_ID,
    );
    let outsider = user_token(
        &server,
        OTHER_APP_USER_TOKEN,
        OTHER_APP_ID,
        fixture::ALICE_ID,
    );
    let path = format!(
        "user/installations/{}/repositories",
        fixture::INSTALLATION_ID
    );

    // When each lists the repositories of the installation
    let hers = ok(&alice.get(&path).await);
    let carols = ok(&carol.get(&path).await);

    // Then each gets the repositories that she holds a role on, with that role
    assert_eq!(hers["total_count"], 2);
    assert_eq!(hers["repository_selection"], "selected");
    assert_eq!(hers["repositories"][0]["full_name"], "acme/public");
    assert_eq!(hers["repositories"][0]["permissions"]["admin"], true);
    assert_eq!(carols["total_count"], 1);
    assert_eq!(carols["repositories"][0]["full_name"], "acme/private");
    assert_eq!(
        carols["repositories"][0]["permissions"],
        json!({"admin": false, "maintain": false, "push": false, "triage": false, "pull": true})
    );

    // When alice reads one repository per page
    let second = alice.get(&format!("{path}?per_page=1&page=2")).await;

    // Then the count is of all
    assert_eq!(ok(&second)["total_count"], 2);
    assert_eq!(ok(&second)["repositories"][0]["full_name"], "acme/private");

    // When alice, who has not passed the SSO of the other organization, lists the repositories
    // of the installation there, before and after her SSO
    let vault = format!("user/installations/{SSO_INSTALLATION_ID}/repositories");
    let before = ok(&alice.get(&vault).await);
    pass_sso(&server);
    let after = ok(&alice.get(&vault).await);

    // Then its private repository appears only after it
    assert_eq!(before["total_count"], 0);
    assert_eq!(after["total_count"], 1);
    assert_eq!(after["repositories"][0]["full_name"], "acme-sso/vault");

    // When the installation is suspended
    patch_installation(
        &server,
        fixture::INSTALLATION_ID,
        &json!({"suspended": true}),
    )
    .await;
    let suspended = alice.get(&path).await;
    let still_listed = ok(&alice.get("user/installations").await);
    patch_installation(
        &server,
        fixture::INSTALLATION_ID,
        &json!({"suspended": false}),
    )
    .await;

    // Then its repositories are closed to the token, and the installation stays in the list
    assert_eq!(suspended.status, StatusCode::FORBIDDEN);
    assert_eq!(
        still_listed["installations"][0]["suspended_at"],
        "2026-01-01T00:00:00Z"
    );

    // When a classic token asks for the repositories of an installation
    let refused = GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .get(&path)
        .await;

    // Then GitHub answers 404 and names the scopes of a user, as live
    // `gh api -i user/installations/1/repositories` with an OAuth App token answers
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    assert_eq!(refused.header("x-accepted-oauth-scopes"), "read:user, user");

    // When the installation is out of the token's reach: carol has no role in the other
    // organization, the other App's token names this App's installation, a classic token
    // names any, and the ID is unknown
    let classic = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    for (client, id) in [
        (&carol, SSO_INSTALLATION_ID),
        (&outsider, fixture::INSTALLATION_ID),
        (&classic, fixture::INSTALLATION_ID),
        (&alice, 5999),
    ] {
        let answer = client
            .get(&format!("user/installations/{id}/repositories"))
            .await;

        // Then there is nothing to find
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{id}");
    }
}

#[tokio::test]
async fn a_repository_admin_adds_and_removes_a_repository_of_an_installation() {
    // Given the installation on acme with the public repository, and classic tokens of alice,
    // an owner, of carol, who can read the private repository, and of bob, who cannot see it
    let server = setup().start().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let carol = GoGithub::new(&server).with_token(fixture::CAROL_TOKEN);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let reader = user_token(
        &server,
        ALICE_USER_TOKEN,
        fixture::APP_ID,
        fixture::ALICE_ID,
    );
    let listed = format!(
        "user/installations/{}/repositories",
        fixture::INSTALLATION_ID
    );
    let private = format!("{listed}/{}", fixture::PRIVATE_REPO_ID);
    let public = format!("{listed}/{}", fixture::PUBLIC_REPO_ID);

    // When alice adds the private repository
    let answer = alice.call(Method::PUT, &private).await;

    // Then the installation holds it, and the App is told in her name
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let payload = event(&server, "installation_repositories", "added").await;
    assert_eq!(
        payload["repositories_added"][0]["full_name"],
        "acme/private"
    );
    assert_eq!(payload["repositories_removed"], json!([]));
    assert_eq!(payload["repository_selection"], "selected");
    assert_eq!(payload["sender"]["login"], fixture::ALICE);
    assert_eq!(payload["requester"]["login"], fixture::ALICE);
    assert_eq!(ok(&reader.get(&listed).await)["total_count"], 2);

    // When she adds it again
    let answer = alice.call(Method::PUT, &private).await;

    // Then nothing changes and no event is sent
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(events(&server).await, Vec::<Value>::new());

    // When she removes the public repository
    let answer = alice.call(Method::DELETE, &public).await;

    // Then only the private one is left
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let payload = event(&server, "installation_repositories", "removed").await;
    assert_eq!(
        payload["repositories_removed"][0]["full_name"],
        "acme/public"
    );
    assert_eq!(payload["sender"]["login"], fixture::ALICE);
    assert_eq!(payload["requester"], Value::Null);
    let left = ok(&reader.get(&listed).await);
    assert_eq!(left["total_count"], 1);
    assert_eq!(left["repositories"][0]["full_name"], "acme/private");

    // When she removes the private repository, the last one that the installation holds
    let answer = alice.call(Method::DELETE, &private).await;

    // Then GitHub refuses it, and the installation keeps the repository
    assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(answer.json()["errors"][0]["resource"], "Installation");
    assert_eq!(answer.json()["errors"][0]["code"], "custom");
    assert_eq!(events(&server).await, Vec::<Value>::new());
    assert_eq!(ok(&reader.get(&listed).await)["total_count"], 1);

    // When carol, who is no admin of the repository, asks for the change
    for method in [Method::PUT, Method::DELETE] {
        let answer = carol.call(method.clone(), &private).await;

        // Then GitHub refuses it
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method}");
    }

    // When an installation token, which no user stands behind, asks for the change
    let minted = app(&server)
        .post(
            &format!(
                "app/installations/{}/access_tokens",
                fixture::INSTALLATION_ID
            ),
            &json!({}),
        )
        .await;
    let installation = GoGithub::new(&server).with_token(minted.json()["token"].as_str().unwrap());
    for method in [Method::PUT, Method::DELETE] {
        let answer = installation.call(method.clone(), &private).await;

        // Then GitHub names the permission that the route accepts
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method}");
        assert_eq!(
            answer.header("x-accepted-github-permissions"),
            "installation_repositories=write"
        );
    }

    // When the repository or the installation is not there for the caller: bob cannot see the
    // private repository, the repository belongs to another account,
    // whose SSO alice has passed, and the ID is unknown
    pass_sso(&server);
    let elsewhere = format!("{listed}/{VAULT_REPO_ID}");
    let unknown = format!(
        "user/installations/5999/repositories/{}",
        fixture::PUBLIC_REPO_ID
    );
    for (client, path) in [(&bob, &private), (&alice, &elsewhere), (&alice, &unknown)] {
        for method in [Method::PUT, Method::DELETE] {
            let answer = client.call(method.clone(), path).await;

            // Then there is nothing to find
            assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method} {path}");
        }
    }
}

#[tokio::test]
async fn a_repository_change_follows_sso_and_takes_an_archived_repository() {
    // Given alice, an owner of both organizations who has not passed the SSO of the second,
    // and bob, who cannot see the archived private repository of the first
    let server = setup().start().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let listed = format!(
        "user/installations/{}/repositories",
        fixture::INSTALLATION_ID
    );

    // When alice names a private repository of an organization that enforces SSO, before her
    // SSO, for the installation of another account
    let elsewhere = alice
        .call(Method::PUT, &format!("{listed}/{VAULT_REPO_ID}"))
        .await;

    // Then that installation has no such repository to take, and no SSO is asked
    assert_eq!(elsewhere.status, StatusCode::NOT_FOUND);

    // When she names it for the installation of its own organization
    let all = format!("user/installations/{SSO_INSTALLATION_ID}/repositories/{VAULT_REPO_ID}");
    for method in [Method::PUT, Method::DELETE] {
        let answer = alice.call(method.clone(), &all).await;

        // Then GitHub asks for SSO
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method}");
        assert!(
            answer.header("x-github-sso").starts_with("required; url="),
            "{method}"
        );
    }
    pass_sso(&server);

    // When the repository is archived
    let attic = format!("{listed}/{ATTIC_REPO_ID}");
    let hidden = bob.call(Method::PUT, &attic).await;
    let added = alice.call(Method::PUT, &attic).await;

    // Then a caller who cannot see it finds nothing, and an admin adds it as any other
    assert_eq!(hidden.status, StatusCode::NOT_FOUND);
    assert_eq!(added.status, StatusCode::NO_CONTENT);
    let payload = event(&server, "installation_repositories", "added").await;
    assert_eq!(payload["repositories_added"][0]["full_name"], "acme/attic");

    // When bob names a public repository of another account, on which he holds no role
    let foreign = format!("{listed}/{ALICE_REPO_ID}");
    let answer = bob.call(Method::PUT, &foreign).await;

    // Then the installation has no such repository to take, whatever his role
    assert_eq!(answer.status, StatusCode::NOT_FOUND);

    // When the installation holds every repository of its account
    let added = alice.call(Method::PUT, &all).await;
    let removed = alice.call(Method::DELETE, &all).await;

    // Then an add changes nothing, and a remove is refused, as the selection must be `selected`
    assert_eq!(added.status, StatusCode::NO_CONTENT);
    assert_eq!(removed.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(events(&server).await, Vec::<Value>::new());
}

#[tokio::test]
async fn an_admin_change_of_repositories_and_suspension_sends_each_event_with_its_state() {
    // Given an active installation with one repository
    let server = setup().start().await;

    // When one admin request adds a repository and suspends the installation
    let answer = server
        .admin(
            Method::PATCH,
            &format!("installation/{}", fixture::INSTALLATION_ID),
            Some(&json!({"suspended": true, "repositories": ["public", "private"]})),
        )
        .await;

    // Then the repository event already shows the suspension, and the suspension event follows
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    let first = events(&server).await;
    let [added, suspend] = &first[..] else {
        panic!("expected two events, got {first:?}");
    };
    assert_eq!(added["event"], "installation_repositories");
    assert_eq!(added["payload"]["action"], "added");
    assert_eq!(added["payload"]["requester"], Value::Null);
    assert_eq!(
        added["payload"]["installation"]["suspended_at"],
        "2026-01-01T00:00:00Z"
    );
    assert_eq!(suspend["event"], "installation");
    assert_eq!(suspend["payload"]["action"], "suspend");

    // When one admin request removes a repository and lifts the suspension
    let answer = server
        .admin(
            Method::PATCH,
            &format!("installation/{}", fixture::INSTALLATION_ID),
            Some(&json!({"suspended": false, "repositories": ["private"]})),
        )
        .await;

    // Then the removal shows the installation as it was before the change, still suspended,
    // and the event of the lifted suspension follows
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    let second = events(&server).await;
    let [removed, unsuspend] = &second[..] else {
        panic!("expected two events, got {second:?}");
    };
    assert_eq!(removed["payload"]["action"], "removed");
    assert_eq!(
        removed["payload"]["repositories_removed"][0]["full_name"],
        "acme/public"
    );
    assert_eq!(
        removed["payload"]["installation"]["suspended_at"],
        "2026-01-01T00:00:00Z"
    );
    assert_eq!(
        unsuspend["payload"]["installation"]["suspended_at"],
        Value::Null
    );
    assert_eq!(unsuspend["payload"]["action"], "unsuspend");
}

#[tokio::test]
async fn narrowing_an_installation_of_all_repositories_sends_an_empty_removed_list() {
    // Given an installation that an admin request widens to all repositories of its account
    let server = setup().start().await;
    let path = format!("installation/{}", fixture::INSTALLATION_ID);
    let widened = server
        .admin(
            Method::PATCH,
            &path,
            Some(&json!({"repository_selection": "all"})),
        )
        .await;
    assert_eq!(widened.status, StatusCode::OK, "{:?}", widened.body);
    let added = event(&server, "installation_repositories", "added").await;
    assert_eq!(added["repository_selection"], "all");

    // When it is narrowed to one selected repository
    let narrowed = server
        .admin(
            Method::PATCH,
            &path,
            Some(&json!({"repositories": ["public"]})),
        )
        .await;

    // Then the App is told of the removal with an empty list, as GitHub's payload description
    // says of a change from `all` to `selected`, and with the installation as it was before
    assert_eq!(narrowed.status, StatusCode::OK, "{:?}", narrowed.body);
    let removed = event(&server, "installation_repositories", "removed").await;
    assert_eq!(removed["repository_selection"], "selected");
    assert_eq!(removed["repositories_removed"], json!([]));
    assert_eq!(removed["repositories_added"], json!([]));
    assert_eq!(removed["installation"]["repository_selection"], "all");
}

#[tokio::test]
async fn a_user_access_token_of_the_app_changes_the_repositories_of_its_installation() {
    // Given the installation on acme with the public repository, alice's user access token of
    // its App, which holds the permission that GitHub names for the change, and her user
    // access token of another App
    let server = setup().start().await;
    let granted = server
        .admin(
            Method::PATCH,
            "app/fixture-app",
            Some(&json!({"permissions": {
                "contents": "write", "issues": "write", "pull_requests": "write",
                "checks": "write", "metadata": "read", "installation_repositories": "write"
            }})),
        )
        .await;
    assert_eq!(granted.status, StatusCode::OK, "{:?}", granted.body);
    let alice = user_token(
        &server,
        ALICE_USER_TOKEN,
        fixture::APP_ID,
        fixture::ALICE_ID,
    );
    let outsider = user_token(
        &server,
        OTHER_APP_USER_TOKEN,
        OTHER_APP_ID,
        fixture::ALICE_ID,
    );
    let private = format!(
        "user/installations/{}/repositories/{}",
        fixture::INSTALLATION_ID,
        fixture::PRIVATE_REPO_ID
    );

    // When she adds the private repository, which the installation does not hold yet
    let added = alice.call(Method::PUT, &private).await;

    // Then the change is taken as from a classic token, in her name
    assert_eq!(added.status, StatusCode::NO_CONTENT);
    let payload = event(&server, "installation_repositories", "added").await;
    assert_eq!(
        payload["repositories_added"][0]["full_name"],
        "acme/private"
    );
    assert_eq!(payload["sender"]["login"], fixture::ALICE);

    // When the token of the other App, which lacks the permission, asks for the change
    let refused = outsider.call(Method::PUT, &private).await;

    // Then GitHub names the permission that the route accepts
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(
        refused.header("x-accepted-github-permissions"),
        "installation_repositories=write"
    );

    // When the other App holds the permission and its token names this App's installation
    let granted = server
        .admin(
            Method::PATCH,
            "app/other-app",
            Some(&json!({"permissions": {"installation_repositories": "write"}})),
        )
        .await;
    assert_eq!(granted.status, StatusCode::OK, "{:?}", granted.body);
    for method in [Method::PUT, Method::DELETE] {
        let answer = outsider.call(method.clone(), &private).await;

        // Then there is no such installation for it
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method}");
    }

    // When she removes the repository again
    let removed = alice.call(Method::DELETE, &private).await;

    // Then the installation is back to the public repository
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    let payload = event(&server, "installation_repositories", "removed").await;
    assert_eq!(
        payload["repositories_removed"][0]["full_name"],
        "acme/private"
    );
}

fn scoped(server: &TestServer, value: &str, permissions: &[&str]) -> GoGithub {
    user_token(server, value, fixture::APP_ID, fixture::ALICE_ID);
    let permissions = permissions
        .iter()
        .map(|name| ((*name).to_owned(), hubdouble_model::Access::Write))
        .collect::<BTreeMap<_, _>>();
    server
        .server
        .services()
        .store
        .update(|tx| {
            let token = tx.table::<Tokens>().by_value(value).cloned();
            let token = token.unwrap_or_else(|| panic!("the token {value}"));
            tx.table_mut::<Tokens>().replace(Token {
                installation_id: Some(fixture::INSTALLATION_ID),
                repo_ids: Some(vec![fixture::PUBLIC_REPO_ID]),
                permissions,
                ..(*token).clone()
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("scope the token {value}: {e:?}"));
    GoGithub::new(server).with_token(value)
}

#[tokio::test]
async fn a_scoped_or_suspended_user_access_token_does_not_change_other_repositories() {
    // Given the installation on acme with both repositories, and alice's user access token of
    // its App, which holds the permission that GitHub names for the change
    let server = setup().start().await;
    let granted = server
        .admin(
            Method::PATCH,
            "app/fixture-app",
            Some(&json!({"permissions": {
                "contents": "write", "issues": "write", "pull_requests": "write",
                "checks": "write", "metadata": "read", "installation_repositories": "write"
            }})),
        )
        .await;
    assert_eq!(granted.status, StatusCode::OK, "{:?}", granted.body);
    patch_installation(
        &server,
        fixture::INSTALLATION_ID,
        &json!({"repositories": ["public", "private"]}),
    )
    .await;
    let alice = user_token(
        &server,
        ALICE_USER_TOKEN,
        fixture::APP_ID,
        fixture::ALICE_ID,
    );
    let private = format!(
        "user/installations/{}/repositories/{}",
        fixture::INSTALLATION_ID,
        fixture::PRIVATE_REPO_ID
    );

    // When her token is scoped to the installation and the public repository, first without
    // and then with the permission among its own
    let without = scoped(&server, "ghu_a11ce_scoped_without_the_permission", &[])
        .call(Method::DELETE, &private)
        .await;
    let outside = scoped(
        &server,
        "ghu_a11ce_scoped_with_the_permission000",
        &["installation_repositories"],
    )
    .call(Method::DELETE, &private)
    .await;

    // Then the first lacks the permission, and the second is refused as every scoped token,
    // since the change would move its own scope
    assert_eq!(without.status, StatusCode::FORBIDDEN);
    assert_eq!(
        without.header("x-accepted-github-permissions"),
        "installation_repositories=write"
    );
    assert_eq!(outside.status, StatusCode::FORBIDDEN);

    // When the installation is suspended
    patch_installation(
        &server,
        fixture::INSTALLATION_ID,
        &json!({"suspended": true}),
    )
    .await;
    let suspended = alice.call(Method::DELETE, &private).await;
    let hidden = alice
        .call(
            Method::PUT,
            &format!(
                "user/installations/{}/repositories/{BOB_REPO_ID}",
                fixture::INSTALLATION_ID
            ),
        )
        .await;
    patch_installation(
        &server,
        fixture::INSTALLATION_ID,
        &json!({"suspended": false}),
    )
    .await;

    // Then the App's token changes nothing, and a private repository of another account
    // answers as one that does not exist
    assert_eq!(suspended.status, StatusCode::FORBIDDEN);
    assert_eq!(hidden.status, StatusCode::NOT_FOUND);

    // When the suspension is lifted and she removes the repository with her whole token
    let removed = alice.call(Method::DELETE, &private).await;

    // Then the change is taken
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn an_installation_never_holds_the_permission_of_user_access_tokens() {
    // Given an App seeded with the permission that GitHub names for a repository change by a
    // user access token, and an installation of it seeded without permissions of its own
    let server = setup()
        .entry(json!({
            "kind": "app", "id": 4010, "slug": "changer", "owner": fixture::ALICE,
            "public_key": fixture::APP_PUBLIC_KEY,
            "webhook": {"url": format!("{{{{env \"{}\"}}}}", fixture::WEBHOOK_URL_ENV),
                        "secret": fixture::WEBHOOK_SECRET},
            "permissions": {"contents": "read", "emails": "read",
                            "installation_repositories": "write"}
        }))
        .entry(json!({
            "kind": "installation", "id": 5010, "app": "changer", "account": fixture::BOB
        }))
        .start()
        .await;

    // When the installation is read, and suspended so that its event is sent
    let read = server.admin(Method::GET, "installation/5010", None).await;
    let suspended = server
        .admin(
            Method::PATCH,
            "installation/5010",
            Some(&json!({"suspended": true})),
        )
        .await;

    // Then it holds the App's other permissions only, with the emails permission, which the
    // App holds as `emails`, under the name of the REST schema, and its payload names it as
    // the pinned webhook schema does
    assert_eq!(
        read.json()["permissions"],
        json!({"contents": "read", "email_addresses": "read"})
    );
    assert_eq!(suspended.status, StatusCode::OK, "{:?}", suspended.body);
    let payload = event(&server, "installation", "suspend").await;
    assert_eq!(
        payload["installation"]["permissions"],
        json!({"contents": "read", "emails": "read"})
    );

    // When an admin request sends back the permissions that the read answered, and another
    // installation of the App is made
    let same = server
        .admin(
            Method::PATCH,
            "installation/5010",
            Some(&json!({"permissions": read.json()["permissions"]})),
        )
        .await;
    assert_eq!(events(&server).await, Vec::<Value>::new());
    let made = server
        .admin(
            Method::POST,
            "installation",
            Some(&json!({"app": "changer", "account": fixture::CAROL,
                         "permissions": {"email_addresses": "read"}})),
        )
        .await;

    // Then the answered name is taken as the App's grant and as no change, so no event is
    // sent, and the new installation's event names the permission as the other installation
    // events do
    assert_eq!(same.status, StatusCode::OK, "{:?}", same.body);
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.body);
    let created = event(&server, "installation", "created").await;
    assert_eq!(
        created["installation"]["permissions"],
        json!({"emails": "read"})
    );

    // When an admin request names the permission for the installation
    let named = server
        .admin(
            Method::PATCH,
            "installation/5010",
            Some(&json!({"permissions": {"installation_repositories": "write"}})),
        )
        .await;

    // Then it is refused
    assert_eq!(named.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn the_key_permission_reads_under_its_schema_name_and_its_other_name_is_no_change() {
    // Given an App seeded with the key permission under the name of GitHub's REST reference,
    // and an installation of it seeded without permissions of its own
    let server = setup()
        .entry(json!({
            "kind": "app", "id": 4011, "slug": "keyring", "owner": fixture::ALICE,
            "public_key": fixture::APP_PUBLIC_KEY,
            "webhook": {"url": format!("{{{{env \"{}\"}}}}", fixture::WEBHOOK_URL_ENV),
                        "secret": fixture::WEBHOOK_SECRET},
            "permissions": {"contents": "read", "keys": "read"}
        }))
        .entry(json!({
            "kind": "installation", "id": 5011, "app": "keyring", "account": fixture::BOB
        }))
        .start()
        .await;

    // When the installation is read, and an admin request sends back what the read answered
    let read = server.admin(Method::GET, "installation/5011", None).await;
    let same = server
        .admin(
            Method::PATCH,
            "installation/5011",
            Some(&json!({"permissions": read.json()["permissions"]})),
        )
        .await;

    // Then the read names the permission as the permission schema does, and the other name
    // is taken as no change, so no event is sent
    assert_eq!(
        read.json()["permissions"],
        json!({"contents": "read", "git_ssh_keys": "read"})
    );
    assert_eq!(same.status, StatusCode::OK, "{:?}", same.body);
    assert_eq!(events(&server).await, Vec::<Value>::new());
}

#[tokio::test]
async fn the_lists_of_a_user_access_token_answer_304_to_their_own_tag() {
    // Given alice's user access token of the App
    let server = setup().start().await;
    let alice = user_token(
        &server,
        ALICE_USER_TOKEN,
        fixture::APP_ID,
        fixture::ALICE_ID,
    );

    for path in [
        "user/installations".to_owned(),
        format!(
            "user/installations/{}/repositories",
            fixture::INSTALLATION_ID
        ),
    ] {
        // When she reads a list, and reads it again with the tag of the first answer
        let read = alice.get(&path).await;
        let mut tagged = http::HeaderMap::new();
        let tag = http::HeaderValue::from_str(read.header("etag"))
            .unwrap_or_else(|e| panic!("the tag of {path}: {e}"));
        tagged.insert(http::header::IF_NONE_MATCH, tag);
        let again = alice.call_headers(Method::GET, &path, tagged).await;

        // Then the unchanged list is not sent again
        assert_eq!(read.status, StatusCode::OK, "{path}");
        assert_eq!(again.status, StatusCode::NOT_MODIFIED, "{path}");
        assert_eq!(again.body.len(), 0, "{path}");
    }
}

#[tokio::test]
async fn the_uninstall_answers_202_to_the_api_version_that_documents_it() {
    // Given an installation of the fixture App, and another one of it on alice
    let server = setup().start().await;
    let app = app(&server);

    // When the App uninstalls each, once with the newer API version and once without one
    let mut newer = http::HeaderMap::new();
    newer.insert(
        "x-github-api-version",
        http::HeaderValue::from_static("2026-03-10"),
    );
    let accepted = app
        .call_headers(
            Method::DELETE,
            &format!("app/installations/{}", fixture::INSTALLATION_ID),
            newer,
        )
        .await;
    let done = app
        .call(
            Method::DELETE,
            &format!("app/installations/{ALICE_INSTALLATION_ID}"),
        )
        .await;

    // Then each version answers its own documented status, and both installations are gone
    assert_eq!(accepted.status, StatusCode::ACCEPTED);
    assert_eq!(done.status, StatusCode::NO_CONTENT);
    for id in [fixture::INSTALLATION_ID, ALICE_INSTALLATION_ID] {
        let read = app.get(&format!("app/installations/{id}")).await;
        assert_eq!(read.status, StatusCode::NOT_FOUND, "{id}");
    }
}

#[tokio::test]
async fn a_permission_that_the_app_gives_up_leaves_its_installations_at_once() {
    // Given the fixture App and its installation on acme, which may write issues and contents
    let server = setup().start().await;
    let path = format!("installation/{}", fixture::INSTALLATION_ID);
    let raised = server
        .admin(
            Method::PATCH,
            "app/fixture-app",
            Some(&json!({"permissions": {
                "contents": "write", "issues": "write", "pull_requests": "write",
                "checks": "write", "metadata": "write"
            }})),
        )
        .await;
    assert_eq!(raised.status, StatusCode::OK, "{:?}", raised.body);
    patch_installation(
        &server,
        fixture::INSTALLATION_ID,
        &json!({"permissions": {"contents": "write", "issues": "write",
                                "metadata": "write", "pull_requests": "read"}}),
    )
    .await;
    let before = server.admin(Method::GET, &path, None).await.json();
    assert_eq!(before["permissions"]["issues"], "write");
    assert_eq!(before["permissions"]["contents"], "write");

    // When the App's registration drops the issues permission and lowers contents and metadata
    // to read
    let changed = server
        .admin(
            Method::PATCH,
            "app/fixture-app",
            Some(&json!({"permissions": {
                "contents": "read", "pull_requests": "write", "checks": "write",
                "metadata": "read"
            }})),
        )
        .await;

    // Then the installation no longer holds what the App gave up, holds contents and metadata
    // at the App's lower level, and keeps the rest
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);
    let after = server.admin(Method::GET, &path, None).await.json();
    let permissions = &after["permissions"];
    assert_eq!(permissions.get("issues"), None);
    assert_eq!(permissions["metadata"], "read");
    assert_eq!(permissions["contents"], "read");
    assert_eq!(permissions["pull_requests"], "read");
}

#[tokio::test]
async fn an_sso_blocked_repository_counts_toward_the_installations_only_after_sso() {
    // Given carol's user access token of the App, the installation in the organization that
    // enforces SSO, and carol a member of that organization
    let server = setup()
        .entry(json!({"kind": "org_membership", "org": fixture::SSO_ORG, "login": fixture::CAROL}))
        .start()
        .await;
    let carol = user_token(
        &server,
        CAROL_USER_TOKEN,
        fixture::APP_ID,
        fixture::CAROL_ID,
    );

    // When carol, a member and a collaborator of the vault in the organization that enforces SSO,
    // which is the only repository of an installation there, lists the installations before
    // and after her SSO
    let vault_only = server
        .admin(
            Method::PATCH,
            &format!("installation/{SSO_INSTALLATION_ID}"),
            Some(&json!({"repositories": ["vault"]})),
        )
        .await;
    assert_eq!(vault_only.status, StatusCode::OK, "{:?}", vault_only.body);
    server.deliveries_in_queue_order().await;
    let collaborator = server
        .admin(
            Method::PUT,
            &format!(
                "repository/{}/vault/collaborators/{}",
                fixture::SSO_ORG,
                fixture::CAROL
            ),
            Some(&json!({"permission": "read"})),
        )
        .await;
    assert_eq!(
        collaborator.status,
        StatusCode::NO_CONTENT,
        "{:?}",
        collaborator.body
    );
    let ids = |page: &Value| -> Vec<i64> {
        page["installations"]
            .as_array()
            .map_or_default(|all| all.iter().filter_map(|i| i["id"].as_i64()).collect())
    };
    let before = ids(&ok(&carol.get("user/installations").await));
    server
        .server
        .services()
        .store
        .update(|tx| hubdouble_auth::record_sso(tx, fixture::CAROL_ID, fixture::SSO_ORG_ID))
        .unwrap_or_else(|e| panic!("record the SSO: {e:?}"));
    let after = ids(&ok(&carol.get("user/installations").await));

    // Then the installation counts for her only once her SSO lets her read the repository
    assert!(!before.contains(&SSO_INSTALLATION_ID), "{before:?}");
    assert!(after.contains(&SSO_INSTALLATION_ID), "{after:?}");
}

#[tokio::test]
async fn a_scoped_user_token_holds_only_the_permissions_of_its_own() {
    // Given the installation on acme, which may write issues, and alice's user access tokens
    // scoped to its public repository: one without permissions of its own, one with issues
    let server = setup().start().await;
    let body = json!({"title": "Scoped"});

    // When each opens an issue on the public repository
    let without = scoped(&server, "ghu_a11ce_scoped_with_no_permissions00", &[])
        .call_json(Method::POST, "repos/acme/public/issues", &body)
        .await;
    let with = scoped(
        &server,
        "ghu_a11ce_scoped_with_the_issues_write0",
        &["issues"],
    )
    .call_json(Method::POST, "repos/acme/public/issues", &body)
    .await;

    // Then only the token that holds the permission opens it, as a scoped token takes the
    // lower of its own level and the installation's
    assert_eq!(without.status, StatusCode::FORBIDDEN, "{:?}", without.body);
    assert_eq!(with.status, StatusCode::CREATED, "{:?}", with.body);
}

#[tokio::test]
async fn an_installation_token_answers_the_key_permission_under_its_schema_name() {
    // Given the installation on acme, holding the key permission under the name of GitHub's
    // REST reference
    let server = setup().start().await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            let held = tx.table::<Installations>().get(fixture::INSTALLATION_ID);
            let held = held.cloned().unwrap_or_else(|| panic!("the installation"));
            let mut permissions = held.permissions.clone();
            permissions.insert("keys".to_owned(), hubdouble_model::Access::Read);
            tx.table_mut::<Installations>()
                .replace(hubdouble_model::Installation {
                    permissions,
                    ..(*held).clone()
                })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("give the installation the key permission: {e:?}"));

    // When the App mints a token of it
    let path = format!(
        "app/installations/{}/access_tokens",
        fixture::INSTALLATION_ID
    );
    let answer = app(&server).post(&path, &json!({})).await;

    // Then the token's permissions name it as the permission schema does
    assert_eq!(answer.status, StatusCode::CREATED, "{:?}", answer.body);
    let minted = answer.json();
    assert_eq!(minted["permissions"]["git_ssh_keys"], "read", "{minted:?}");
    assert_eq!(minted["permissions"].get("keys"), None, "{minted:?}");
}

#[tokio::test]
async fn an_app_giving_up_a_tokens_only_permission_leaves_the_token_no_wider() {
    // Given a stored installation token that names only the contents read, of an installation
    // that may also write issues
    let server = setup().start().await;
    let token = "ghs_contents_only_token_of_the_installation0";
    let now = server.clock.now();
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: token.to_owned(),
                kind: TokenKind::Installation,
                app_id: Some(fixture::APP_ID),
                installation_id: Some(fixture::INSTALLATION_ID),
                user_id: None,
                repo_ids: None,
                permissions: BTreeMap::from([(
                    "contents".to_owned(),
                    hubdouble_model::Access::Read,
                )]),
                scopes: Vec::new(),
                expires_at: Some(now.plus_seconds(3600)),
                revoked: false,
                owner_seeded: false,
                created_at: now,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("add the token: {e:?}"));

    // When the App gives up the contents permission and keeps the issues write
    let granted = server
        .admin(
            Method::PATCH,
            "app/fixture-app",
            Some(&json!({"permissions": {
                "issues": "write", "pull_requests": "write", "checks": "write",
                "metadata": "read"
            }})),
        )
        .await;
    assert_eq!(granted.status, StatusCode::OK, "{:?}", granted.body);
    let opened = GoGithub::new(&server)
        .with_token(token)
        .call_json(
            Method::POST,
            "repos/acme/public/issues",
            &json!({"title": "Wider"}),
        )
        .await;

    // Then the token holds none of the installation's other permissions
    assert_eq!(opened.status, StatusCode::FORBIDDEN, "{:?}", opened.body);
}
