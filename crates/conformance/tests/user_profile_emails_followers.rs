use std::collections::BTreeMap;

use http::Method;
use hubdouble_model::{Timestamp, Token, TokenKind};
use hubdouble_store::{Accounts, Tokens};
use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const APP_WITHOUT_ACCOUNT_PERMISSIONS: &str = "ghu_alice_without_account_permissions";
const APP_WITH_ACCOUNT_PERMISSIONS: &str = "ghu_alice_with_account_permissions";
const ACCOUNT_APP_ID: i64 = 4020;
const EMAIL_SCOPE_TOKEN: &str = "ghp_alice_with_only_user_email";
const NO_SCOPE_TOKEN: &str = "ghp_alice_without_scopes";
const APP_THAT_IS_GONE: &str = "ghu_alice_of_an_app_that_is_gone";
const MISSING_APP_ID: i64 = 4999;
const OAUTH_WITHOUT_SCOPES: &str = "gho_alice_user_token_without_scopes";
const OAUTH_WITH_EMAIL_SCOPE: &str = "gho_alice_user_token_with_user_email";

async fn start() -> TestServer {
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "app", "id": ACCOUNT_APP_ID, "slug": "account-app",
                   "owner": fixture::ORG, "public_key": fixture::APP_PUBLIC_KEY,
                   "permissions": {"profile": "write", "email_addresses": "write",
                                   "followers": "write"},
                   "events": []}),
        )
        .entry(
            json!({"kind": "token", "user": fixture::ALICE, "token": EMAIL_SCOPE_TOKEN,
                      "scopes": ["user:email"]}),
        )
        .entry(
            json!({"kind": "token", "user": fixture::ALICE, "token": NO_SCOPE_TOKEN,
                      "scopes": []}),
        )
        .start()
        .await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            for (token, app_id, scopes) in [
                (
                    APP_WITHOUT_ACCOUNT_PERMISSIONS,
                    Some(fixture::APP_ID),
                    vec![],
                ),
                (APP_WITH_ACCOUNT_PERMISSIONS, Some(ACCOUNT_APP_ID), vec![]),
                (APP_THAT_IS_GONE, Some(MISSING_APP_ID), vec![]),
                (OAUTH_WITHOUT_SCOPES, None, vec![]),
                (OAUTH_WITH_EMAIL_SCOPE, None, vec!["user:email".to_owned()]),
            ] {
                let id = tx.next_id();
                tx.table_mut::<Tokens>().insert(Token {
                    id,
                    token: token.into(),
                    kind: TokenKind::User,
                    user_id: Some(fixture::ALICE_ID),
                    app_id,
                    installation_id: None,
                    repo_ids: None,
                    permissions: BTreeMap::new(),
                    scopes,
                    expires_at: None,
                    revoked: false,
                    owner_seeded: true,
                    created_at: Timestamp::SEED,
                })?;
            }
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));
    server
}

fn alice(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(fixture::ALICE_TOKEN)
}

fn bob(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(fixture::BOB_TOKEN)
}

fn carol(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(fixture::CAROL_TOKEN)
}

fn body(answer: &Answer, status: u16, what: &str) -> Value {
    assert_eq!(
        answer.status.as_u16(),
        status,
        "{what}: {}",
        String::from_utf8_lossy(&answer.body)
    );
    answer.json()
}

async fn status(client: &GoGithub, method: Method, path: &str) -> u16 {
    client.call(method, path).await.status.as_u16()
}

fn logins(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap_or_else(|| panic!("not a list: {list}"))
        .iter()
        .map(|u| u["login"].as_str().unwrap_or_default())
        .collect()
}

fn addresses(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap_or_else(|| panic!("not a list: {list}"))
        .iter()
        .map(|e| e["email"].as_str().unwrap_or_default())
        .collect()
}

async fn follow(client: &GoGithub, login: &str) {
    let path = format!("user/following/{login}");
    assert_eq!(status(client, Method::PUT, &path).await, 204, "{path}");
}

#[tokio::test]
async fn a_user_updates_their_own_profile() {
    // Given alice, whose profile holds a name and an email
    let server = start().await;
    let alice = alice(&server);

    // When she updates every other profile field
    let updated = alice
        .call_json(
            Method::PATCH,
            "user",
            &json!({"name": "Alice Liddell", "blog": "https://alice.example",
                    "twitter_username": "alice_l", "company": "Acme", "location": "Oxford",
                    "hireable": true, "bio": "Curious."}),
        )
        .await;

    // Then the answer is her private profile with the new values and the email she kept
    let user = body(&updated, 200, "update");
    assert_eq!(user["login"], "alice");
    assert_eq!(user["name"], "Alice Liddell");
    assert_eq!(user["blog"], "https://alice.example");
    assert_eq!(user["twitter_username"], "alice_l");
    assert_eq!(user["company"], "Acme");
    assert_eq!(user["location"], "Oxford");
    assert_eq!(user["hireable"], true);
    assert_eq!(user["bio"], "Curious.");
    assert_eq!(user["email"], "alice@example.com");
    assert!(user["plan"].is_object(), "{user}");

    // And another user reads the same public profile
    let public = body(&bob(&server).get("users/alice").await, 200, "read");
    assert_eq!(public["name"], "Alice Liddell");
    assert_eq!(public["hireable"], true);
    assert_eq!(public["bio"], "Curious.");
    assert!(public.get("plan").is_none(), "{public}");

    // When she clears two fields with null
    let cleared = alice
        .call_json(
            Method::PATCH,
            "user",
            &json!({"twitter_username": null, "hireable": null}),
        )
        .await;

    // Then only those fields change
    let user = body(&cleared, 200, "clear");
    assert_eq!(user["twitter_username"], Value::Null);
    assert_eq!(user["hireable"], Value::Null);
    assert_eq!(user["email"], "alice@example.com");
    assert_eq!(user["name"], "Alice Liddell");
}

#[tokio::test]
async fn the_profile_email_is_one_of_the_users_verified_addresses() {
    // Given alice with her primary address and an address that GitHub has not verified
    let server = start().await;
    let alice = alice(&server);
    let set = |email: Value| {
        let alice = alice.clone();
        async move {
            let answer = alice
                .call_json(Method::PATCH, "user", &json!({"email": email}))
                .await;
            body(&answer, 200, "profile email")["email"].clone()
        }
    };
    alice
        .post("user/emails", &json!({"emails": ["alice@work.example"]}))
        .await;

    // When she sets an address she does not hold, and the unverified one
    let unknown = set(json!("nobody@example.com")).await;
    let unverified = set(json!("alice@work.example")).await;

    // Then the profile keeps its email
    assert_eq!(unknown, "alice@example.com");
    assert_eq!(unverified, "alice@example.com");

    // When GitHub verifies the address and she sets it
    server
        .admin(
            Method::POST,
            "user_email",
            Some(&json!({"user": "alice", "email": "alice@work.example"})),
        )
        .await;
    let verified = set(json!("ALICE@work.example")).await;

    // Then the profile shows it, it is the public address, and the primary one stays primary
    assert_eq!(verified, "alice@work.example");
    assert_eq!(
        body(&alice.get("user/emails").await, 200, "list"),
        json!([{"email": "alice@example.com", "primary": true, "verified": true,
                "visibility": null},
               {"email": "alice@work.example", "primary": false, "verified": true,
                "visibility": "public"}])
    );
    assert_eq!(
        addresses(&body(&alice.get("user/public_emails").await, 200, "public")),
        ["alice@work.example"]
    );

    // When she clears the profile email
    let cleared = set(json!("")).await;

    // Then no address is public, and she holds the same addresses
    assert_eq!(cleared, Value::Null);
    assert_eq!(
        body(&alice.get("user/public_emails").await, 200, "public"),
        json!([])
    );
    assert_eq!(
        addresses(&body(&alice.get("user/emails").await, 200, "list")),
        ["alice@example.com", "alice@work.example"]
    );

    // When she deletes the address that the profile shows
    set(json!("alice@work.example")).await;
    let deleted = alice
        .call_json(
            Method::DELETE,
            "user/emails",
            &json!({"emails": ["alice@work.example"]}),
        )
        .await;

    // Then the profile shows none
    assert_eq!(deleted.status.as_u16(), 204);
    let profile = body(&bob(&server).get("users/alice").await, 200, "profile");
    assert_eq!(profile["email"], Value::Null);
}

#[tokio::test]
async fn a_private_primary_email_keeps_the_profile_email_hidden() {
    // Given alice hides her primary address
    let server = start().await;
    let alice = alice(&server);
    let hidden = alice
        .call_json(
            Method::PATCH,
            "user/email/visibility",
            &json!({"visibility": "private"}),
        )
        .await;
    assert_eq!(hidden.status.as_u16(), 200);

    // When she sends that address as her profile email
    let updated = alice
        .call_json(
            Method::PATCH,
            "user",
            &json!({"email": "alice@example.com", "bio": "still private"}),
        )
        .await;

    // Then the rest of the update applies, and neither she nor another user reads the address
    let user = body(&updated, 200, "update");
    assert_eq!(user["bio"], "still private");
    assert_eq!(user["email"], Value::Null);
    let profile = body(&bob(&server).get("users/alice").await, 200, "profile");
    assert_eq!(profile["email"], Value::Null);
}

#[tokio::test]
async fn a_user_without_an_email_gets_no_address_from_a_profile_update() {
    // Given bob, who has no email
    let server = start().await;
    let bob = bob(&server);
    let list = |bob: GoGithub| async move { body(&bob.get("user/emails").await, 200, "list") };

    // When he sends a profile email
    let updated = bob
        .call_json(Method::PATCH, "user", &json!({"email": "bob@new.example"}))
        .await;

    // Then he holds no address, has no primary one, and the address is free for alice
    assert_eq!(body(&updated, 200, "update")["email"], Value::Null);
    assert_eq!(list(bob.clone()).await, json!([]));
    let visibility = bob
        .call_json(
            Method::PATCH,
            "user/email/visibility",
            &json!({"visibility": "private"}),
        )
        .await;
    assert_eq!(visibility.status.as_u16(), 404);
    let added = alice(&server)
        .post("user/emails", &json!({"emails": ["bob@new.example"]}))
        .await;
    assert_eq!(added.status.as_u16(), 201);

    // When he adds an address and deletes it again
    bob.post("user/emails", &json!({"emails": ["bob@work.example"]}))
        .await;
    let deleted = bob
        .call_json(
            Method::DELETE,
            "user/emails",
            &json!({"emails": ["bob@work.example"]}),
        )
        .await;

    // Then he holds none again
    assert_eq!(deleted.status.as_u16(), 204);
    assert_eq!(list(bob.clone()).await, json!([]));
}

#[tokio::test]
async fn two_seeded_users_with_one_email_do_not_both_hold_it() {
    // Given dana is created with the email that alice holds, after alice's addresses changed
    let server = start().await;
    let alice = alice(&server);
    alice
        .post("user/emails", &json!({"emails": ["alice@work.example"]}))
        .await;
    let created = server
        .admin(
            Method::POST,
            "user",
            Some(&json!({"login": "dana", "email": "Alice@example.com",
                         "tokens": [{"token": "ghp_dana"}]})),
        )
        .await;
    assert_eq!(created.status.as_u16(), 201, "{:?}", created.body);
    let dana = GoGithub::new(&server).with_token("ghp_dana");

    // When dana reads and changes her addresses
    let before = body(&dana.get("user/emails").await, 200, "list");
    let added = dana
        .post("user/emails", &json!({"emails": ["dana@example.com"]}))
        .await;
    let after = body(&dana.get("user/emails").await, 200, "list");

    // Then she never holds alice's address, and alice keeps it
    assert_eq!(before, json!([]));
    assert_eq!(added.status.as_u16(), 201);
    assert_eq!(addresses(&after), ["dana@example.com"]);
    assert_eq!(
        addresses(&body(&alice.get("user/emails").await, 200, "list")),
        ["alice@example.com", "alice@work.example"]
    );
}

#[tokio::test]
async fn the_older_of_two_untouched_users_with_one_email_holds_it_whoever_writes_first() {
    // Given erin and then dana are created with one email, and neither changed an address
    let server = start().await;
    for (login, email) in [
        ("erin", "shared@example.com"),
        ("dana", "SHARED@example.com"),
    ] {
        let created = server
            .admin(
                Method::POST,
                "user",
                Some(&json!({"login": login, "email": email,
                             "tokens": [{"token": format!("ghp_{login}")}]})),
            )
            .await;
        assert_eq!(created.status.as_u16(), 201, "{:?}", created.body);
    }
    let erin = GoGithub::new(&server).with_token("ghp_erin");
    let dana = GoGithub::new(&server).with_token("ghp_dana");
    let list =
        |client: GoGithub| async move { body(&client.get("user/emails").await, 200, "list") };

    // When both read their addresses
    let erins = list(erin.clone()).await;
    let danas = list(dana.clone()).await;

    // Then only erin, the older account, holds the address
    assert_eq!(addresses(&erins), ["shared@example.com"]);
    assert_eq!(danas, json!([]));

    // When dana, the younger account, writes first
    let added = dana
        .post("user/emails", &json!({"emails": ["dana@example.com"]}))
        .await;
    let taken = dana
        .post("user/emails", &json!({"emails": ["shared@example.com"]}))
        .await;

    // Then erin still holds it as her primary address, and dana cannot add it
    assert_eq!(added.status.as_u16(), 201);
    assert_eq!(taken.status.as_u16(), 422);
    assert_eq!(addresses(&list(dana).await), ["dana@example.com"]);
    let erins = list(erin.clone()).await;
    assert_eq!(addresses(&erins), ["shared@example.com"]);
    assert_eq!(erins[0]["primary"], true);
    let hidden = erin
        .call_json(
            Method::PATCH,
            "user/email/visibility",
            &json!({"visibility": "private"}),
        )
        .await;
    assert_eq!(hidden.status.as_u16(), 200);
}

#[tokio::test]
async fn a_user_created_with_an_unverified_email_shows_no_public_address() {
    // Given finn is created with an email that GitHub has not verified
    let server = start().await;
    let created = server
        .admin(
            Method::POST,
            "user",
            Some(&json!({"login": "finn", "email": "finn@example.com",
                         "verified_email": false, "tokens": [{"token": "ghp_finn"}]})),
        )
        .await;
    assert_eq!(created.status.as_u16(), 201, "{:?}", created.body);
    let finn = GoGithub::new(&server).with_token("ghp_finn");
    let unverified = json!([{"email": "finn@example.com", "primary": true, "verified": false,
                             "visibility": null}]);

    // When the profile and the lists are read, before and after he adds an address
    let profile = body(&alice(&server).get("users/finn").await, 200, "profile");
    let list = body(&finn.get("user/emails").await, 200, "list");
    let public = body(&finn.get("user/public_emails").await, 200, "public");
    finn.post("user/emails", &json!({"emails": ["finn@work.example"]}))
        .await;
    let later = body(&alice(&server).get("users/finn").await, 200, "profile");
    let later_public = body(&finn.get("user/public_emails").await, 200, "public");

    // Then he holds the address as an unverified primary one, and nothing shows it
    assert_eq!(profile["email"], Value::Null);
    assert_eq!(list, unverified);
    assert_eq!(public, json!([]));
    assert_eq!(later["email"], Value::Null);
    assert_eq!(later_public, json!([]));
}

#[tokio::test]
async fn an_address_that_loses_its_verification_leaves_the_profile() {
    // Given alice shows a verified second address on her profile
    let server = start().await;
    let alice = alice(&server);
    let seed = |verified: bool| {
        let server = &server;
        async move {
            let answer = server
                .admin(
                    Method::POST,
                    "user_email",
                    Some(&json!({"user": "alice", "email": "alice@work.example",
                                 "verified": verified})),
                )
                .await;
            assert_eq!(answer.status.as_u16(), 201, "{:?}", answer.body);
        }
    };
    seed(true).await;
    let shown = alice
        .call_json(
            Method::PATCH,
            "user",
            &json!({"email": "alice@work.example"}),
        )
        .await;
    assert_eq!(body(&shown, 200, "shown")["email"], "alice@work.example");

    // When the admin API marks that address unverified
    seed(false).await;

    // Then the profile and the public list show no address
    let profile = body(&bob(&server).get("users/alice").await, 200, "profile");
    assert_eq!(profile["email"], Value::Null);
    assert_eq!(
        body(&alice.get("user/public_emails").await, 200, "public"),
        json!([])
    );
}

#[tokio::test]
async fn the_profile_email_leaves_the_address_that_names_the_account_as_it_was() {
    // Given alice, whose account email attributes her commits
    let server = start().await;
    let alice = alice(&server);
    let account_email = || {
        server
            .server
            .services()
            .store
            .view(|tx| {
                Ok(tx
                    .table::<Accounts>()
                    .get(fixture::ALICE_ID)
                    .and_then(|a| a.email.clone()))
            })
            .unwrap_or_else(|error| panic!("{error}"))
    };

    // When she hides her primary address and clears her profile email
    let hidden = alice
        .call_json(
            Method::PATCH,
            "user/email/visibility",
            &json!({"visibility": "private"}),
        )
        .await;
    let cleared = alice
        .call_json(Method::PATCH, "user", &json!({"email": ""}))
        .await;

    // Then the profile shows none, and the account keeps the address
    assert_eq!(hidden.status.as_u16(), 200);
    assert_eq!(body(&cleared, 200, "cleared")["email"], Value::Null);
    assert_eq!(account_email().as_deref(), Some("alice@example.com"));
}

#[tokio::test]
async fn an_address_outside_ascii_is_refused_so_that_case_has_one_spelling() {
    // Given alice
    let server = start().await;
    let alice = alice(&server);

    // When she adds addresses whose capitals and small letters fold in more than one way
    let capitals = alice
        .post("user/emails", &json!({"emails": ["ΑΣ@example.com"]}))
        .await;
    let small = alice
        .post("user/emails", &json!({"emails": ["alice@exämple.com"]}))
        .await;

    // Then both are refused, as the description's email format takes neither
    assert_eq!(capitals.status.as_u16(), 422);
    assert_eq!(small.status.as_u16(), 422);
}

#[tokio::test]
async fn an_unverified_primary_email_is_not_shown_on_the_profile() {
    // Given bob's primary address, which GitHub has not verified
    let server = start().await;
    let bob = bob(&server);
    let seeded = server
        .admin(
            Method::POST,
            "user_email",
            Some(
                &json!({"user": "bob", "email": "bob@example.com", "primary": true,
                         "verified": false}),
            ),
        )
        .await;
    assert_eq!(seeded.status.as_u16(), 201, "{:?}", seeded.body);

    // When he makes it public
    let shown = bob
        .call_json(
            Method::PATCH,
            "user/email/visibility",
            &json!({"visibility": "public"}),
        )
        .await;

    // Then the profile and the public list show no address
    assert_eq!(shown.status.as_u16(), 200);
    assert_eq!(
        body(&bob.get("user").await, 200, "user")["email"],
        Value::Null
    );
    assert_eq!(
        body(&bob.get("user/public_emails").await, 200, "public"),
        json!([])
    );
    assert_eq!(
        body(&bob.get("user/emails").await, 200, "list"),
        json!([{"email": "bob@example.com", "primary": true, "verified": false,
                "visibility": null}])
    );
}

#[tokio::test]
async fn a_follow_changes_the_last_modified_time_of_both_profiles() {
    // Given the Last-Modified times of alice's and bob's profiles
    let server = start().await;
    let anonymous = GoGithub::new(&server);
    let read = |login: &'static str, since: Option<String>| {
        let anonymous = anonymous.clone();
        async move {
            let mut headers = http::HeaderMap::new();
            if let Some(since) = since {
                headers.insert(
                    http::header::IF_MODIFIED_SINCE,
                    since.parse().unwrap_or_else(|e| panic!("{since}: {e}")),
                );
            }
            anonymous
                .call_headers(Method::GET, &format!("users/{login}"), headers)
                .await
        }
    };
    let alice_before = read("alice", None).await.header("last-modified").to_owned();
    let bob_before = read("bob", None).await.header("last-modified").to_owned();
    assert_eq!(
        read("alice", Some(alice_before.clone()))
            .await
            .status
            .as_u16(),
        304
    );

    // When bob follows alice a minute later
    server.clock.advance(60);
    follow(&bob(&server), "alice").await;

    // Then a read conditional on the old time answers each new profile
    let alice_after = read("alice", Some(alice_before.clone())).await;
    let bob_after = read("bob", Some(bob_before)).await;
    assert_eq!(body(&alice_after, 200, "alice")["followers"], 1);
    assert_eq!(body(&bob_after, 200, "bob")["following"], 1);
    assert_ne!(alice_after.header("last-modified"), alice_before);

    // When bob unfollows her another minute later
    let followed_at = alice_after.header("last-modified").to_owned();
    server.clock.advance(60);
    let unfollowed = status(&bob(&server), Method::DELETE, "user/following/alice").await;
    assert_eq!(unfollowed, 204);

    // Then the profile changes again
    let again = read("alice", Some(followed_at)).await;
    assert_eq!(body(&again, 200, "alice")["followers"], 0);
}

#[tokio::test]
async fn a_profile_field_of_the_wrong_type_is_refused_with_422_and_changes_nothing() {
    // Given alice
    let server = start().await;
    let alice = alice(&server);

    // When she sends a number for a string, a string for a boolean, and a list for the object
    let name = alice
        .call_json(Method::PATCH, "user", &json!({"name": 1, "bio": "kept?"}))
        .await;
    let hireable = alice
        .call_json(Method::PATCH, "user", &json!({"hireable": "yes"}))
        .await;
    let list = alice
        .call_json(
            Method::PATCH,
            "user",
            &json!(["Mallory", null, null, null, null, null, null, false]),
        )
        .await;

    // Then each is refused and the profile is as it was
    assert_eq!(name.status.as_u16(), 422);
    assert_eq!(hireable.status.as_u16(), 422);
    assert_eq!(list.status.as_u16(), 422);
    let user = body(&alice.get("user").await, 200, "read");
    assert_eq!(user["name"], "Alice");
    assert_eq!(user["bio"], Value::Null);
    assert_eq!(user["hireable"], Value::Null);
}

#[tokio::test]
async fn an_app_user_token_needs_the_account_permission_of_each_operation() {
    // Given alice's user token of an App that holds no account permission
    let server = start().await;
    let denied = GoGithub::new(&server).with_token(APP_WITHOUT_ACCOUNT_PERMISSIONS);
    let operations = [
        (Method::PATCH, "user", "profile=write"),
        (Method::GET, "user/emails", "emails=read"),
        (Method::GET, "user/public_emails", "emails=read"),
        (Method::POST, "user/emails", "emails=write"),
        (Method::DELETE, "user/emails", "emails=write"),
        (Method::PATCH, "user/email/visibility", "emails=write"),
        (Method::GET, "user/followers", "followers=read"),
        (Method::GET, "user/following", "followers=read"),
        (Method::GET, "user/following/bob", "followers=read"),
        (Method::PUT, "user/following/bob", "followers=write"),
        (Method::DELETE, "user/following/bob", "followers=write"),
    ];

    for (method, path, permission) in &operations {
        // When the token calls the operation
        let answer = if [Method::PATCH, Method::POST].contains(method) {
            denied.call_json(method.clone(), path, &json!({})).await
        } else {
            denied.call(method.clone(), path).await
        };

        // Then GitHub answers 403 and names the permission it accepts
        assert_eq!(answer.status.as_u16(), 403, "{method} {path}");
        assert_eq!(
            answer.header("x-accepted-github-permissions"),
            *permission,
            "{method} {path}"
        );
    }

    // When a user token of an App with the account permissions calls them
    let allowed = GoGithub::new(&server).with_token(APP_WITH_ACCOUNT_PERMISSIONS);
    let profile = allowed
        .call_json(Method::PATCH, "user", &json!({"bio": "by an App"}))
        .await;
    let emails = allowed.get("user/emails").await;

    // Then they pass, and the write permission covers the read
    assert_eq!(body(&profile, 200, "profile")["bio"], "by an App");
    assert_eq!(
        addresses(&body(&emails, 200, "emails")),
        ["alice@example.com"]
    );
    assert_eq!(
        status(&allowed, Method::PUT, "user/following/bob").await,
        204
    );
    assert_eq!(
        logins(&body(
            &allowed.get("user/following").await,
            200,
            "following"
        )),
        ["bob"]
    );
}

#[tokio::test]
async fn a_classic_token_needs_the_scope_of_each_operation() {
    // Given alice's classic tokens with only user:email and with no scope
    let server = start().await;
    let email_scope = GoGithub::new(&server).with_token(EMAIL_SCOPE_TOKEN);
    let no_scope = GoGithub::new(&server).with_token(NO_SCOPE_TOKEN);

    // When each reads and writes
    let read = email_scope.get("user/emails").await;
    let add = email_scope
        .post("user/emails", &json!({"emails": ["alice@new.example"]}))
        .await;
    let unread = no_scope.get("user/emails").await;
    let followers = no_scope.get("user/followers").await;
    let follow = no_scope.call(Method::PUT, "user/following/bob").await;
    let profile = no_scope
        .call_json(Method::PATCH, "user", &json!({"bio": "no"}))
        .await;

    // Then user:email reads emails but does not add one, and no scope reads followers but
    // neither a follow nor a profile update, and finds no emails, as live GitHub answers a
    // token without the scope (`gh api -i user/emails`, 2026-12-01)
    assert_eq!(read.status.as_u16(), 200);
    assert_eq!(add.status.as_u16(), 403);
    assert_eq!(add.header("x-accepted-oauth-scopes"), "user");
    assert_eq!(unread.status.as_u16(), 404);
    assert_eq!(unread.header("x-accepted-oauth-scopes"), "user, user:email");
    assert_eq!(followers.status.as_u16(), 200);
    assert_eq!(follow.status.as_u16(), 403);
    assert_eq!(follow.header("x-accepted-oauth-scopes"), "user:follow");
    assert_eq!(profile.status.as_u16(), 403);
    assert_eq!(profile.header("x-accepted-oauth-scopes"), "user");
}

#[tokio::test]
async fn a_user_token_without_an_app_needs_scopes_and_one_of_a_missing_app_is_refused() {
    // Given alice's user tokens that name no App, with and without user:email, and one whose
    // App no longer exists
    let server = start().await;
    let without = GoGithub::new(&server).with_token(OAUTH_WITHOUT_SCOPES);
    let with = GoGithub::new(&server).with_token(OAUTH_WITH_EMAIL_SCOPE);
    let orphan = GoGithub::new(&server).with_token(APP_THAT_IS_GONE);

    // When each reads her emails and follows bob
    let hidden = status(&without, Method::GET, "user/emails").await;
    let unfollowed = status(&without, Method::PUT, "user/following/bob").await;
    let read = status(&with, Method::GET, "user/emails").await;
    let lost = orphan.get("user/emails").await;
    let lost_follow = status(&orphan, Method::PUT, "user/following/bob").await;

    // Then only the scope reads the emails, and the token of the missing App holds no permission
    assert_eq!((hidden, unfollowed, read), (404, 403, 200));
    assert_eq!(lost.status.as_u16(), 403);
    assert_eq!(lost.header("x-accepted-github-permissions"), "emails=read");
    assert_eq!(lost_follow, 403);
    assert_eq!(status(&orphan, Method::GET, "user").await, 200);
}

#[tokio::test]
async fn the_account_operations_ask_an_anonymous_caller_to_sign_in() {
    // Given no credentials
    let server = start().await;
    let anonymous = GoGithub::new(&server);

    // When the caller reads their emails and followers and follows someone
    let emails = status(&anonymous, Method::GET, "user/emails").await;
    let followers = status(&anonymous, Method::GET, "user/followers").await;
    let follow = status(&anonymous, Method::PUT, "user/following/bob").await;

    // Then each answers 401
    assert_eq!((emails, followers, follow), (401, 401, 401));
}

#[tokio::test]
async fn a_user_adds_lists_and_deletes_email_addresses() {
    // Given alice, whose account email is her verified primary address
    let server = start().await;
    let alice = alice(&server);
    let first = body(&alice.get("user/emails").await, 200, "list");
    assert_eq!(
        first,
        json!([{"email": "alice@example.com", "primary": true, "verified": true,
                "visibility": "public"}])
    );

    // When she adds addresses in each body form GitHub takes
    let keyed = alice
        .post(
            "user/emails",
            &json!({"emails": ["alice@work.example", "Alice@Home.example"]}),
        )
        .await;
    let listed = alice
        .post("user/emails", &json!(["alice@list.example"]))
        .await;
    let single = alice.post("user/emails", &json!("alice@one.example")).await;

    // Then each answers 201 with the added addresses, unverified and not primary
    assert_eq!(
        body(&keyed, 201, "keyed"),
        json!([{"email": "alice@work.example", "primary": false, "verified": false,
                "visibility": null},
               {"email": "Alice@Home.example", "primary": false, "verified": false,
                "visibility": null}])
    );
    assert_eq!(
        addresses(&body(&listed, 201, "listed")),
        ["alice@list.example"]
    );
    assert_eq!(
        addresses(&body(&single, 201, "single")),
        ["alice@one.example"]
    );

    // And the list holds all of them, while the public list holds only the primary one
    let all = body(&alice.get("user/emails").await, 200, "list");
    assert_eq!(
        addresses(&all),
        [
            "alice@example.com",
            "alice@work.example",
            "Alice@Home.example",
            "alice@list.example",
            "alice@one.example"
        ]
    );
    let public = body(&alice.get("user/public_emails").await, 200, "public");
    assert_eq!(addresses(&public), ["alice@example.com"]);

    // When she pages the list
    let paged = alice.get("user/emails?per_page=2&page=2").await;

    // Then the page and its Link follow GitHub's pagination
    assert_eq!(
        addresses(&body(&paged, 200, "page")),
        ["Alice@Home.example", "alice@list.example"]
    );
    assert!(paged.header("link").contains("rel=\"next\""));
    assert!(paged.header("link").contains("rel=\"prev\""));

    // When she deletes two of them, one in another case
    let deleted = alice
        .call_json(
            Method::DELETE,
            "user/emails",
            &json!({"emails": ["alice@home.example", "alice@one.example"]}),
        )
        .await;

    // Then they are gone and the profile email stays
    assert_eq!(deleted.status.as_u16(), 204);
    let rest = body(&alice.get("user/emails").await, 200, "list");
    assert_eq!(
        addresses(&rest),
        [
            "alice@example.com",
            "alice@work.example",
            "alice@list.example"
        ]
    );
    let user = body(&alice.get("user").await, 200, "user");
    assert_eq!(user["email"], "alice@example.com");
}

#[tokio::test]
async fn an_email_that_is_malformed_taken_or_missing_is_refused_with_422() {
    // Given alice and bob, where bob holds an address
    let server = start().await;
    let alice = alice(&server);
    let bobs = bob(&server)
        .post("user/emails", &json!({"emails": ["bob@example.com"]}))
        .await;
    assert_eq!(bobs.status.as_u16(), 201);

    // When alice adds a malformed address, bob's address, her own again, and nothing
    let malformed = alice
        .post("user/emails", &json!({"emails": ["not-an-address"]}))
        .await;
    let bad_domain = alice
        .post("user/emails", &json!({"emails": ["alice@example?.com"]}))
        .await;
    assert_eq!(bad_domain.status.as_u16(), 422);
    let too_long = "a".repeat(65);
    for local in ["a..b", ".ab", "ab.", "a,b", "a<b", too_long.as_str()] {
        let address = format!("{local}@example.com");
        let bad_local = alice
            .post("user/emails", &json!({"emails": [address]}))
            .await;
        assert_eq!(bad_local.status.as_u16(), 422, "{local}");
    }
    let longest = format!("{}@example.com", "a".repeat(64));
    let fits = alice
        .post("user/emails", &json!({"emails": [longest]}))
        .await;
    assert_eq!(fits.status.as_u16(), 201);
    let removed = alice
        .call_json(Method::DELETE, "user/emails", &json!({"emails": [longest]}))
        .await;
    assert_eq!(removed.status.as_u16(), 204);
    let label = "d".repeat(63);
    let long_domain = format!("a@{label}.{label}.{label}.{}", "d".repeat(62));
    let wide = alice
        .post("user/emails", &json!({"emails": [long_domain]}))
        .await;
    assert_eq!(wide.status.as_u16(), 422);
    for domain in [
        "ab--cd.example",
        "xn--bcher-kva.example",
        "-x.example",
        "x-.example",
        "x_y.example",
        "example",
        ".example.com",
        "example.com.",
        "[127.0.0.1]",
    ] {
        let address = format!("probe@{domain}");
        let bad_label = alice
            .post("user/emails", &json!({"emails": [address]}))
            .await;
        assert_eq!(bad_label.status.as_u16(), 422, "{domain}");
    }
    for address in [
        "a.b+c@example.co",
        "a@1.2",
        "a@x.y-z.example",
        "a_b@a-b.c-d.example",
        "!#$%&'*+/=?^_`{|}~-@example.com",
    ] {
        let accepted = alice
            .post("user/emails", &json!({"emails": [address]}))
            .await;
        assert_eq!(accepted.status.as_u16(), 201, "{address}");
        let removed = alice
            .call_json(Method::DELETE, "user/emails", &json!({"emails": [address]}))
            .await;
        assert_eq!(removed.status.as_u16(), 204, "{address}");
    }
    let taken = alice
        .post(
            "user/emails",
            &json!({"emails": ["alice@fresh.example", "BOB@example.com"]}),
        )
        .await;
    let own = alice
        .post("user/emails", &json!({"emails": ["alice@example.com"]}))
        .await;
    let empty = alice.post("user/emails", &json!({"emails": []})).await;
    let missing = alice.post("user/emails", &json!({})).await;
    let keyed_string = alice
        .post("user/emails", &json!({"emails": "alice@keyed.example"}))
        .await;
    assert_eq!(keyed_string.status.as_u16(), 422);

    // Then each is refused, with the field named where an address is at fault
    let error = &body(&malformed, 422, "malformed")["errors"][0];
    assert_eq!(error["field"], "email");
    assert_eq!(error["code"], "invalid");
    assert_eq!(
        body(&taken, 422, "taken")["errors"][0]["code"],
        "already_exists"
    );
    assert_eq!(own.status.as_u16(), 422);
    assert_eq!(empty.status.as_u16(), 422);
    assert_eq!(missing.status.as_u16(), 422);

    // And a refused request adds none of its addresses
    let list = body(&alice.get("user/emails").await, 200, "list");
    assert_eq!(addresses(&list), ["alice@example.com"]);
}

#[tokio::test]
async fn deleting_an_email_needs_an_address_the_user_holds_that_is_not_primary() {
    // Given alice with her primary address and one more, and bob with one
    let server = start().await;
    let alice = alice(&server);
    let delete = |emails: Value| {
        let alice = alice.clone();
        async move {
            alice
                .call_json(Method::DELETE, "user/emails", &json!({"emails": emails}))
                .await
                .status
                .as_u16()
        }
    };
    alice
        .post("user/emails", &json!({"emails": ["alice@work.example"]}))
        .await;
    bob(&server)
        .post("user/emails", &json!({"emails": ["bob@example.com"]}))
        .await;

    // When she deletes an unknown address, bob's, her primary one, and none
    let unknown = delete(json!(["nobody@example.com"])).await;
    let others = delete(json!(["alice@work.example", "bob@example.com"])).await;
    let primary = delete(json!(["alice@example.com"])).await;
    let none = delete(json!([])).await;

    // Then the first two answer 404, the others 422, and every address is still there
    assert_eq!((unknown, others, primary, none), (404, 404, 422, 422));
    let list = body(&alice.get("user/emails").await, 200, "list");
    assert_eq!(
        addresses(&list),
        ["alice@example.com", "alice@work.example"]
    );
    let bobs = body(&bob(&server).get("user/emails").await, 200, "list");
    assert_eq!(addresses(&bobs), ["bob@example.com"]);
}

#[tokio::test]
async fn the_primary_email_visibility_shows_and_hides_the_public_email() {
    // Given alice with a public primary address
    let server = start().await;
    let alice = alice(&server);

    // When she makes it private
    let hidden = alice
        .call_json(
            Method::PATCH,
            "user/email/visibility",
            &json!({"visibility": "private"}),
        )
        .await;

    // Then the answer is the primary address as private, and no public email remains
    assert_eq!(
        body(&hidden, 200, "private"),
        json!([{"email": "alice@example.com", "primary": true, "verified": true,
                "visibility": "private"}])
    );
    let public = body(&alice.get("user/public_emails").await, 200, "public");
    assert_eq!(public, json!([]));
    let profile = body(&bob(&server).get("users/alice").await, 200, "profile");
    assert_eq!(profile["email"], Value::Null);
    let list = body(&alice.get("user/emails").await, 200, "list");
    assert_eq!(list[0]["visibility"], "private");

    // When she makes it public again
    let shown = alice
        .call_json(
            Method::PATCH,
            "user/email/visibility",
            &json!({"visibility": "public"}),
        )
        .await;

    // Then the public list and the profile show it
    assert_eq!(body(&shown, 200, "public")[0]["visibility"], "public");
    let public = body(&alice.get("user/public_emails").await, 200, "public");
    assert_eq!(addresses(&public), ["alice@example.com"]);
    let profile = body(&bob(&server).get("users/alice").await, 200, "profile");
    assert_eq!(profile["email"], "alice@example.com");
}

#[tokio::test]
async fn an_unknown_visibility_is_422_and_a_user_without_a_primary_email_is_404() {
    // Given alice with a primary address and bob without any
    let server = start().await;
    let set = |client: GoGithub, body: Value| async move {
        client
            .call_json(Method::PATCH, "user/email/visibility", &body)
            .await
            .status
            .as_u16()
    };

    // When alice sends an unknown value and no value, and bob a valid one
    let unknown = set(alice(&server), json!({"visibility": "internal"})).await;
    let missing = set(alice(&server), json!({})).await;
    let no_primary = set(bob(&server), json!({"visibility": "private"})).await;

    // Then GitHub refuses the first two and finds no address for the third
    assert_eq!((unknown, missing, no_primary), (422, 422, 404));
    let list = body(&alice(&server).get("user/emails").await, 200, "list");
    assert_eq!(list[0]["visibility"], "public");
}

#[tokio::test]
async fn the_admin_api_verifies_an_email_and_makes_it_primary() {
    // Given bob, who added an address that only GitHub can verify
    let server = start().await;
    let bob = bob(&server);
    bob.post("user/emails", &json!({"emails": ["bob@example.com"]}))
        .await;
    let unverified = body(&bob.get("user/emails").await, 200, "list");
    assert_eq!(unverified[0]["verified"], false);

    // When the admin API verifies it as his primary address
    let seeded = server
        .admin(
            Method::POST,
            "user_email",
            Some(&json!({"user": "bob", "email": "bob@example.com", "primary": true})),
        )
        .await;
    assert_eq!(seeded.status.as_u16(), 201, "{:?}", seeded.body);

    // Then it is his verified public primary address and his profile email
    assert_eq!(
        body(&bob.get("user/emails").await, 200, "list"),
        json!([{"email": "bob@example.com", "primary": true, "verified": true,
                "visibility": "public"}])
    );
    assert_eq!(
        body(&bob.get("user").await, 200, "user")["email"],
        "bob@example.com"
    );

    // When the admin API gives him another private primary address
    let moved = server
        .admin(
            Method::POST,
            "user_email",
            Some(
                &json!({"user": "bob", "email": "bob@private.example", "primary": true,
                         "visibility": "private"}),
            ),
        )
        .await;
    assert_eq!(moved.status.as_u16(), 201, "{:?}", moved.body);

    // Then the first one is no longer primary and the profile shows no email
    assert_eq!(
        body(&bob.get("user/emails").await, 200, "list"),
        json!([{"email": "bob@example.com", "primary": false, "verified": true,
                "visibility": null},
               {"email": "bob@private.example", "primary": true, "verified": true,
                "visibility": "private"}])
    );
    assert_eq!(
        body(&bob.get("user").await, 200, "user")["email"],
        Value::Null
    );

    // When the admin API names an address that alice holds
    let taken = server
        .admin(
            Method::POST,
            "user_email",
            Some(&json!({"user": "bob", "email": "alice@example.com"})),
        )
        .await;

    // Then it is refused
    assert_eq!(taken.status.as_u16(), 422);
}

#[tokio::test]
async fn following_shows_in_both_lists_the_checks_and_the_profile_counts() {
    // Given carol and bob follow alice, in that order, and alice follows carol
    let server = start().await;
    let (alice, bob, carol) = (alice(&server), bob(&server), carol(&server));
    follow(&carol, "alice").await;
    follow(&bob, "ALICE").await;
    follow(&alice, "carol").await;

    // When the lists are read by name and as the signed-in user
    let followers = body(&bob.get("users/alice/followers").await, 200, "followers");
    let own_followers = body(&alice.get("user/followers").await, 200, "own followers");
    let following = body(&carol.get("users/bob/following").await, 200, "following");
    let own_following = body(&alice.get("user/following").await, 200, "own following");

    // Then each lists the accounts in account ID order, as GitHub does
    assert_eq!(logins(&followers), ["bob", "carol"]);
    assert_eq!(followers[0]["id"], fixture::BOB_ID);
    assert_eq!(followers[0]["type"], "User");
    assert_eq!(own_followers, followers);
    assert_eq!(logins(&following), ["alice"]);
    assert_eq!(logins(&own_following), ["carol"]);

    // And the checks answer 204 for a follow and 404 for none
    assert_eq!(
        status(&alice, Method::GET, "user/following/carol").await,
        204
    );
    assert_eq!(status(&alice, Method::GET, "user/following/bob").await, 404);
    let anonymous = GoGithub::new(&server);
    assert_eq!(
        status(&anonymous, Method::GET, "users/bob/following/alice").await,
        204
    );
    assert_eq!(
        status(&anonymous, Method::GET, "users/alice/following/bob").await,
        404
    );
    assert_eq!(
        status(&anonymous, Method::GET, "users/nobody/following/alice").await,
        404
    );

    // And the profile counts both directions
    let profile = body(&anonymous.get("users/alice").await, 200, "profile");
    assert_eq!(profile["followers"], 2);
    assert_eq!(profile["following"], 1);

    // When a page of one follower is read
    let page = anonymous.get("users/alice/followers?per_page=1").await;

    // Then it links to the next page
    assert_eq!(logins(&body(&page, 200, "page")), ["bob"]);
    assert!(page.header("link").contains("page=2>; rel=\"next\""));
}

#[tokio::test]
async fn a_user_list_links_its_pages_by_account_id_and_answers_there() {
    // Given carol and bob follow alice
    let server = start().await;
    follow(&carol(&server), "alice").await;
    follow(&bob(&server), "alice").await;
    let anonymous = GoGithub::new(&server);

    // When her followers are read in pages of one, and the next link is followed
    let first = anonymous.get("users/alice/followers?per_page=1").await;
    let next = first
        .header("link")
        .split(", ")
        .find(|l| l.ends_with("rel=\"next\""))
        .and_then(|l| l.split_once('>'))
        .map(|(url, _)| url.trim_start_matches('<').to_owned())
        .unwrap();
    let path = next.strip_prefix(anonymous.base()).unwrap().to_owned();
    let second = anonymous.get(&path).await;
    let unknown = anonymous.get("user/999999/followers").await;

    // Then the link names her by account ID, as live `users/gaearon/followers?per_page=1`
    // links to `/user/810438/followers?per_page=1&page=2` (2026-12-06), and that page answers
    assert_eq!(
        path,
        format!("user/{}/followers?per_page=1&page=2", fixture::ALICE_ID)
    );
    assert_eq!(logins(&body(&first, 200, "first")), ["bob"]);
    assert_eq!(logins(&body(&second, 200, "second")), ["carol"]);
    assert!(
        second.header("link").contains(&format!(
            "/user/{}/followers?per_page=1&page=1>; rel=\"prev\"",
            fixture::ALICE_ID
        )),
        "{}",
        second.header("link")
    );
    assert_eq!(unknown.status.as_u16(), 404);
}

#[tokio::test]
async fn a_users_gists_asked_with_a_trailing_space_link_by_account_id() {
    // Given the gist list of a user, which takes a login with trailing spaces as that login
    let server = start().await;
    let anonymous = GoGithub::new(&server);

    // When its second page is read with a trailing space after the login
    let page = anonymous
        .get("users/alice%20/gists?per_page=1&page=2")
        .await;

    // Then the page links name the user by account ID, as for the login without the space
    assert_eq!(page.status.as_u16(), 200);
    assert!(
        page.header("link").contains(&format!(
            "/user/{}/gists?per_page=1&page=1>; rel=\"prev\"",
            fixture::ALICE_ID
        )),
        "{}",
        page.header("link")
    );
}

#[tokio::test]
async fn the_ghost_users_lists_link_and_answer_by_its_account_id() {
    // Given GitHub's ghost user, which no seed entry holds
    let server = start().await;
    let anonymous = GoGithub::new(&server);

    // When its followers are read by ID, and its second page by login
    let by_id = anonymous.get("user/10137/followers").await;
    let second = anonymous
        .get("users/ghost/followers?per_page=1&page=2")
        .await;

    // Then both answer, and the page links name it by ID, as live `user/10137/followers` and
    // `users/ghost/followers?per_page=1&page=2` do (2026-12-06)
    assert_eq!(body(&by_id, 200, "by id"), json!([]));
    assert_eq!(body(&second, 200, "second"), json!([]));
    assert!(
        second
            .header("link")
            .contains("/user/10137/followers?per_page=1&page=1>; rel=\"prev\""),
        "{}",
        second.header("link")
    );
}

#[tokio::test]
async fn following_twice_and_unfollowing_twice_answer_204() {
    // Given bob follows alice
    let server = start().await;
    let bob = bob(&server);
    follow(&bob, "alice").await;

    // When he follows her again
    follow(&bob, "alice").await;

    // Then she has one follower
    let anonymous = GoGithub::new(&server);
    let followers = body(
        &anonymous.get("users/alice/followers").await,
        200,
        "followers",
    );
    assert_eq!(logins(&followers), ["bob"]);

    // When he unfollows her twice
    let first = status(&bob, Method::DELETE, "user/following/alice").await;
    let second = status(&bob, Method::DELETE, "user/following/alice").await;

    // Then both answer 204 and she has no follower
    assert_eq!((first, second), (204, 204));
    let followers = body(
        &anonymous.get("users/alice/followers").await,
        200,
        "followers",
    );
    assert_eq!(followers, json!([]));
    assert_eq!(status(&bob, Method::GET, "user/following/alice").await, 404);
}

#[tokio::test]
async fn following_an_unknown_account_is_404_and_following_oneself_is_422() {
    // Given alice
    let server = start().await;
    let alice = alice(&server);

    // When she follows, unfollows and lists an account that does not exist, and follows herself
    let unknown = status(&alice, Method::PUT, "user/following/nobody").await;
    let unfollowed = status(&alice, Method::DELETE, "user/following/nobody").await;
    let followers = status(&alice, Method::GET, "users/nobody/followers").await;
    let following = status(&alice, Method::GET, "users/nobody/following").await;
    let herself = status(&alice, Method::PUT, "user/following/alice").await;

    // Then the unknown account is not found, and she does not follow herself
    assert_eq!(
        (unknown, unfollowed, followers, following),
        (404, 404, 404, 404)
    );
    assert_eq!(herself, 422);
    let own = body(&alice.get("user/following").await, 200, "following");
    assert_eq!(own, json!([]));
}

#[tokio::test]
async fn the_user_list_pages_every_account_by_id_with_since() {
    // Given the fixture's users, organizations and the App's bot
    let server = start().await;
    let anonymous = GoGithub::new(&server);

    // When the first page of two is read
    let first = anonymous.get("users?per_page=2").await;

    // Then it holds the two lowest IDs and links to the accounts after the last one
    let users = body(&first, 200, "first");
    assert_eq!(logins(&users), ["alice", "bob"]);
    assert_eq!(users[1]["id"], fixture::BOB_ID);
    let link = first.header("link");
    let next = format!("users?per_page=2&since={}>; rel=\"next\"", fixture::BOB_ID);
    assert!(link.contains(&next), "{link}");
    assert!(link.ends_with("users{?since}>; rel=\"first\""), "{link}");

    // When the list is read after bob
    let path = format!("users?since={}&per_page=2", fixture::BOB_ID);
    let second = anonymous.get(&path).await;

    // Then users and organizations follow in ID order, and since keeps its place in the Link
    let users = body(&second, 200, "second");
    assert_eq!(logins(&users), ["carol", "acme"]);
    assert_eq!(users[1]["type"], "Organization");
    let next = format!("users?since={}&per_page=2>; rel=\"next\"", fixture::ORG_ID);
    assert!(second.header("link").contains(&next));

    // When the whole list is read
    let all = body(&anonymous.get("users?per_page=100").await, 200, "all");

    // Then it holds the App's bot too, as GitHub lists bots
    assert!(
        all.as_array()
            .is_some_and(|list| list.iter().any(|u| u["type"] == "Bot")),
        "{all}"
    );

    // When the list is read after the ID before the github organization's
    let builtin = anonymous.get("users?since=9918&per_page=1").await;
    let both = anonymous.get("users?since=9918&per_page=2").await;

    // Then the accounts GitHub always has follow in ID order, the ghost user among them, as
    // live `gh api 'users?since=10136&per_page=1'` lists it (2026-12-01)
    assert_eq!(logins(&body(&builtin, 200, "builtin")), ["github"]);
    assert!(
        builtin
            .header("link")
            .contains("users?since=9919&per_page=1>; rel=\"next\"")
    );
    let users = body(&both, 200, "both");
    assert_eq!(logins(&users), ["github", "ghost"]);
    assert_eq!(users[1]["id"], 10137);
    assert!(!both.header("link").contains("rel=\"next\""));

    // When the list is read after the last account and after the largest ID
    let past = anonymous.get("users?since=9000000000").await;
    let largest = anonymous.get("users?since=9223372036854775807").await;
    let beyond = anonymous.get("users?since=9223372036854775808").await;

    // Then it is empty and links only to the first page, also past the largest ID, as live
    // `gh api -i 'users?since=9223372036854775808&per_page=1'` answers (2026-12-01)
    assert_eq!(body(&past, 200, "past"), json!([]));
    assert_eq!(body(&largest, 200, "largest"), json!([]));
    assert_eq!(body(&beyond, 200, "beyond"), json!([]));
    assert!(!past.header("link").contains("rel=\"next\""));
    assert!(past.header("link").contains("rel=\"first\""));

    // When since starts with a number, is longer than any integer, or is no number
    let path = format!("users?since={}oops&per_page=1", fixture::ALICE_ID);
    let prefixed = anonymous.get(&path).await;
    let huge = anonymous
        .get("users?since=99999999999999999999999999999999999999999999999999")
        .await;
    let word = anonymous.get("users?since=oops&per_page=1").await;

    // Then the leading number counts, as live `gh api 'users?since=23oops&per_page=1'` lists
    // the account after 23 (2026-12-01), and no number starts the list
    assert_eq!(logins(&body(&prefixed, 200, "prefixed")), ["bob"]);
    assert_eq!(body(&huge, 200, "huge"), json!([]));
    assert_eq!(logins(&body(&word, 200, "word")), ["alice"]);

    // When since separates its digits with one underscore, and with two
    let grouped = anonymous.get("users?since=1_001&per_page=1").await;
    let doubled = anonymous.get("users?since=1__001&per_page=1").await;

    // Then one underscore joins the digits and two end the number, as live
    // `gh api 'users?since=1_000&per_page=1'` lists the account after 1000 and `1__000` the
    // account after 1 (2026-12-01)
    assert_eq!(fixture::ALICE_ID, 1001);
    assert_eq!(logins(&body(&grouped, 200, "grouped")), ["bob"]);
    assert_eq!(logins(&body(&doubled, 200, "doubled")), ["alice"]);

    // When a space, a vertical tab, and a no-break space stand before the number
    let spaced = anonymous.get("users?since=%201001&per_page=1").await;
    let tabbed = anonymous.get("users?since=%0B1001&per_page=1").await;
    let unbroken = anonymous.get("users?since=%C2%A01001&per_page=1").await;

    // Then only ASCII white space is skipped, as live `gh api 'users?since=%201000&per_page=1'`
    // and `%0B1000` list the account after 1000 and `%C2%A01000` the first account (2026-12-01)
    assert_eq!(logins(&body(&spaced, 200, "spaced")), ["bob"]);
    assert_eq!(logins(&body(&tabbed, 200, "tabbed")), ["bob"]);
    assert_eq!(logins(&body(&unbroken, 200, "unbroken")), ["alice"]);
}

#[tokio::test]
async fn a_profile_email_that_does_not_apply_changes_nothing() {
    // Given erin and then dana are created with one verified email, which only erin holds
    let server = start().await;
    for login in ["erin", "dana"] {
        let created = server
            .admin(
                Method::POST,
                "user",
                Some(&json!({"login": login, "email": "shared@example.com",
                             "tokens": [{"token": format!("ghp_{login}")}]})),
            )
            .await;
        assert_eq!(created.status.as_u16(), 201, "{:?}", created.body);
    }
    let dana = GoGithub::new(&server).with_token("ghp_dana");
    let before = "shared@example.com";
    assert_eq!(
        body(&dana.get("user").await, 200, "before")["email"],
        before
    );

    // When dana sends a profile email that she does not hold
    let updated = dana
        .call_json(
            Method::PATCH,
            "user",
            &json!({"email": "nobody@example.com"}),
        )
        .await;

    // Then her profile email is as it was
    assert_eq!(body(&updated, 200, "updated")["email"], before);
    assert_eq!(body(&dana.get("user").await, 200, "after")["email"], before);
}

#[tokio::test]
async fn the_profile_follows_a_new_spelling_of_the_address_it_shows() {
    // Given alice shows a verified second address on her profile
    let server = start().await;
    let alice = alice(&server);
    let seed = |email: &'static str| {
        let server = &server;
        async move {
            let answer = server
                .admin(
                    Method::POST,
                    "user_email",
                    Some(&json!({"user": "alice", "email": email})),
                )
                .await;
            assert_eq!(answer.status.as_u16(), 201, "{:?}", answer.body);
        }
    };
    seed("alice@work.example").await;
    alice
        .call_json(
            Method::PATCH,
            "user",
            &json!({"email": "alice@work.example"}),
        )
        .await;

    // When the admin API writes the address in another case
    seed("ALICE@work.example").await;

    // Then the profile and the public list show the same spelling
    let profile = body(&bob(&server).get("users/alice").await, 200, "profile");
    let public = body(&alice.get("user/public_emails").await, 200, "public");
    assert_eq!(profile["email"], "ALICE@work.example");
    assert_eq!(addresses(&public), ["ALICE@work.example"]);
}

#[tokio::test]
async fn the_ghost_user_has_empty_follower_lists() {
    // Given the ghost user, which GitHub always has
    let server = start().await;
    let anonymous = GoGithub::new(&server);

    // When its lists are read
    let followers = anonymous.get("users/ghost/followers").await;
    let following = anonymous.get("users/GHOST/following").await;
    let check = status(&anonymous, Method::GET, "users/ghost/following/alice").await;

    // Then they answer 200, as live `gh api users/ghost/followers` does (2026-12-01), and it
    // follows nobody
    assert_eq!(body(&followers, 200, "followers"), json!([]));
    assert_eq!(body(&following, 200, "following"), json!([]));
    assert_eq!(check, 404);
}

#[tokio::test]
async fn deleting_a_user_drops_their_follows_and_frees_their_email_addresses() {
    // Given carol follows alice, bob follows carol, and carol holds two addresses
    let server = start().await;
    let (alice, bob, carol) = (alice(&server), bob(&server), carol(&server));
    follow(&carol, "alice").await;
    follow(&bob, "carol").await;
    follow(&bob, "alice").await;
    server
        .admin(
            Method::POST,
            "user_email",
            Some(&json!({"user": "carol", "email": "carol@example.com", "primary": true})),
        )
        .await;
    carol
        .post("user/emails", &json!({"emails": ["carol@work.example"]}))
        .await;
    carol
        .call_json(Method::PATCH, "user", &json!({"hireable": true}))
        .await;
    let taken = alice
        .post("user/emails", &json!({"emails": ["carol@work.example"]}))
        .await;
    assert_eq!(taken.status.as_u16(), 422);

    // When carol is deleted
    let deleted = server.admin(Method::DELETE, "user/carol", None).await;
    assert_eq!(deleted.status.as_u16(), 204);

    // Then no list or count holds her
    let followers = body(&alice.get("user/followers").await, 200, "followers");
    assert_eq!(logins(&followers), ["bob"]);
    let following = body(&bob.get("user/following").await, 200, "following");
    assert_eq!(logins(&following), ["alice"]);
    let profile = body(&alice.get("users/bob").await, 200, "profile");
    assert_eq!(profile["following"], 1);
    assert_eq!(body(&alice.get("user").await, 200, "user")["followers"], 1);

    // And both of her addresses are free for another user
    let added = alice
        .post(
            "user/emails",
            &json!({"emails": ["carol@work.example", "carol@example.com"]}),
        )
        .await;
    assert_eq!(added.status.as_u16(), 201);

    // And an account created with her login starts without her follows or profile
    let recreated = server
        .admin(Method::POST, "user", Some(&json!({"login": "carol"})))
        .await;
    assert_eq!(recreated.status.as_u16(), 201, "{:?}", recreated.body);
    let profile = body(&alice.get("users/carol").await, 200, "profile");
    assert_eq!(profile["followers"], 0);
    assert_eq!(profile["following"], 0);
    assert_eq!(profile["hireable"], Value::Null);
}

#[tokio::test]
async fn an_address_that_its_holder_deletes_does_not_pass_to_a_younger_account() {
    // Given erin and then dana are created with one email, and erin, who holds it, has
    // another primary address
    let server = start().await;
    for login in ["erin", "dana"] {
        let created = server
            .admin(
                Method::POST,
                "user",
                Some(&json!({"login": login, "email": "shared@example.com",
                             "tokens": [{"token": format!("ghp_{login}")}]})),
            )
            .await;
        assert_eq!(created.status.as_u16(), 201, "{:?}", created.body);
    }
    let erin = GoGithub::new(&server).with_token("ghp_erin");
    let dana = GoGithub::new(&server).with_token("ghp_dana");
    let moved = server
        .admin(
            Method::POST,
            "user_email",
            Some(&json!({"user": "erin", "email": "erin@example.com", "primary": true})),
        )
        .await;
    assert_eq!(moved.status.as_u16(), 201, "{:?}", moved.body);

    // When erin deletes the shared address
    let deleted = erin
        .call_json(
            Method::DELETE,
            "user/emails",
            &json!({"emails": ["shared@example.com"]}),
        )
        .await;

    // Then dana gains no address, and erin can add it again
    assert_eq!(deleted.status.as_u16(), 204);
    assert_eq!(body(&dana.get("user/emails").await, 200, "list"), json!([]));
    let again = erin
        .post("user/emails", &json!({"emails": ["shared@example.com"]}))
        .await;
    assert_eq!(again.status.as_u16(), 201);
}

#[tokio::test]
async fn a_bot_created_with_an_email_holds_it_and_a_malformed_email_is_no_address() {
    // Given a bot created with an email, and a user created with text that is no address
    let server = start().await;
    for entry in [
        json!({"login": "release[bot]", "type": "Bot", "email": "release@example.com",
               "tokens": [{"token": "ghp_release_bot"}]}),
        json!({"login": "gus", "email": "invalid", "tokens": [{"token": "ghp_gus"}]}),
    ] {
        let created = server.admin(Method::POST, "user", Some(&entry)).await;
        assert_eq!(created.status.as_u16(), 201, "{:?}", created.body);
    }
    let bot = GoGithub::new(&server).with_token("ghp_release_bot");
    let gus = GoGithub::new(&server).with_token("ghp_gus");

    // When the bot reads its addresses and adds one, and the user reads theirs
    let before = body(&bot.get("user/emails").await, 200, "list");
    let added = bot
        .post("user/emails", &json!({"emails": ["release@work.example"]}))
        .await;
    let after = body(&bot.get("user/emails").await, 200, "list");
    let profile = body(&bot.get("user").await, 200, "profile");
    let none = body(&gus.get("user/emails").await, 200, "list");

    // Then the bot keeps its primary address and profile email, and the text is no address
    assert_eq!(
        before,
        json!([{"email": "release@example.com", "primary": true, "verified": true,
                "visibility": "public"}])
    );
    assert_eq!(added.status.as_u16(), 201);
    assert_eq!(
        addresses(&after),
        ["release@example.com", "release@work.example"]
    );
    assert_eq!(profile["email"], "release@example.com");
    assert_eq!(none, json!([]));

    // When the admin API verifies the bot's added address
    let verified = server
        .admin(
            Method::POST,
            "user_email",
            Some(&json!({"user": "release[bot]", "email": "release@work.example"})),
        )
        .await;

    // Then it is verified, as a user's is
    assert_eq!(verified.status.as_u16(), 201, "{:?}", verified.body);
    let list = body(&bot.get("user/emails").await, 200, "list");
    assert_eq!(list[1]["verified"], true);

    // When the user whose account email is no address updates and reads the profile
    let updated = gus
        .call_json(Method::PATCH, "user", &json!({"bio": "Updated"}))
        .await;
    let read = GoGithub::new(&server).get("users/gus").await;

    // Then the update applies, and no answer shows the text as an email
    let user = body(&updated, 200, "updated");
    assert_eq!(user["bio"], "Updated");
    assert_eq!(user["email"], Value::Null);
    assert_eq!(body(&read, 200, "read")["email"], Value::Null);
}

#[tokio::test]
async fn a_user_created_with_an_internationalized_domain_holds_that_address() {
    // Given ada is created with an email whose domain is an A-label
    let server = start().await;
    let created = server
        .admin(
            Method::POST,
            "user",
            Some(&json!({"login": "ada", "email": "ada@xn--bcher-kva.de",
                         "tokens": [{"token": "ghp_ada"}]})),
        )
        .await;
    assert_eq!(created.status.as_u16(), 201, "{:?}", created.body);
    let ada = GoGithub::new(&server).with_token("ghp_ada");

    // When her profile and addresses are read, and she hides the address
    let profile = body(
        &GoGithub::new(&server).get("users/ada").await,
        200,
        "profile",
    );
    let list = body(&ada.get("user/emails").await, 200, "list");
    let hidden = ada
        .call_json(
            Method::PATCH,
            "user/email/visibility",
            &json!({"visibility": "private"}),
        )
        .await;

    // Then it is her public primary address, as for any other email
    assert_eq!(profile["email"], "ada@xn--bcher-kva.de");
    assert_eq!(
        list,
        json!([{"email": "ada@xn--bcher-kva.de", "primary": true, "verified": true,
                "visibility": "public"}])
    );
    assert_eq!(body(&hidden, 200, "hidden")[0]["visibility"], "private");
}

#[tokio::test]
async fn a_profile_update_that_changes_nothing_keeps_the_last_modified_time() {
    // Given the Last-Modified time of alice's profile
    let server = start().await;
    let alice = alice(&server);
    let before = alice.get("user").await;
    let read_at = before.header("last-modified").to_owned();
    assert_ne!(read_at, "");

    // When she sends, a minute later, an update without a field, one with the name she has,
    // and one with an email that does not apply
    server.clock.advance(60);
    for same in [
        json!({}),
        json!({"name": "Alice"}),
        json!({"email": "nobody@example.com"}),
    ] {
        let answer = alice.call_json(Method::PATCH, "user", &same).await;

        // Then the profile keeps its time
        assert_eq!(answer.status.as_u16(), 200, "{same}");
        assert_eq!(answer.header("last-modified"), read_at, "{same}");
    }

    // When she changes her name
    let renamed = alice
        .call_json(Method::PATCH, "user", &json!({"name": "Alice L."}))
        .await;

    // Then the time moves
    assert_eq!(body(&renamed, 200, "renamed")["name"], "Alice L.");
    assert_ne!(renamed.header("last-modified"), read_at);
}

#[tokio::test]
async fn a_private_setting_on_a_second_address_does_not_follow_it_to_primary() {
    // Given the admin API adds bob a second address and names it private
    let server = start().await;
    let bob = bob(&server);
    let seed = |entry: Value| {
        let server = &server;
        async move {
            let answer = server.admin(Method::POST, "user_email", Some(&entry)).await;
            assert_eq!(answer.status.as_u16(), 201, "{:?}", answer.body);
        }
    };
    seed(json!({"user": "bob", "email": "bob@example.com", "primary": true})).await;
    seed(json!({"user": "bob", "email": "bob@work.example", "visibility": "private"})).await;

    // When it becomes the primary address without a visibility
    seed(json!({"user": "bob", "email": "bob@work.example", "primary": true})).await;

    // Then it is public, as a new primary address is, and the profile shows it
    assert_eq!(
        body(&bob.get("user/emails").await, 200, "list"),
        json!([{"email": "bob@example.com", "primary": false, "verified": true,
                "visibility": null},
               {"email": "bob@work.example", "primary": true, "verified": true,
                "visibility": "public"}])
    );
    assert_eq!(
        body(&bob.get("user").await, 200, "user")["email"],
        "bob@work.example"
    );
}

#[tokio::test]
async fn a_first_address_write_that_changes_the_profile_email_moves_its_last_modified_time() {
    // Given erin and then dana are created with one verified email, which only erin holds,
    // and the Last-Modified time of dana's profile, which still shows it
    let server = start().await;
    for login in ["erin", "dana"] {
        let created = server
            .admin(
                Method::POST,
                "user",
                Some(&json!({"login": login, "email": "shared@example.com",
                             "tokens": [{"token": format!("ghp_{login}")}]})),
            )
            .await;
        assert_eq!(created.status.as_u16(), 201, "{:?}", created.body);
    }
    let anonymous = GoGithub::new(&server);
    let before = anonymous.get("users/dana").await;
    assert_eq!(body(&before, 200, "before")["email"], "shared@example.com");
    let read_at = before.header("last-modified").to_owned();

    // When dana adds her first address a minute later
    server.clock.advance(60);
    let added = GoGithub::new(&server)
        .with_token("ghp_dana")
        .post("user/emails", &json!({"emails": ["dana@example.com"]}))
        .await;
    assert_eq!(added.status.as_u16(), 201);

    // Then a read conditional on the old time answers the profile without the email
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::IF_MODIFIED_SINCE,
        read_at.parse().unwrap_or_else(|e| panic!("{read_at}: {e}")),
    );
    let after = anonymous
        .call_headers(Method::GET, "users/dana", headers)
        .await;
    assert_eq!(body(&after, 200, "after")["email"], Value::Null);
}
