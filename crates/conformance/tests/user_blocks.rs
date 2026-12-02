use std::collections::BTreeMap;

use http::Method;
use hubdouble_model::{Timestamp, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const WITHOUT_USER_SCOPE: &str = "ghp_alice_with_only_user_follow";
const APP_WITHOUT_BLOCKING: &str = "ghu_alice_without_the_blocking_permission";
const APP_WITH_BLOCKING: &str = "ghu_alice_with_the_blocking_permission";
const BLOCKING_APP_ID: i64 = 4050;

async fn start() -> TestServer {
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "app", "id": BLOCKING_APP_ID, "slug": "blocking-app",
                   "owner": fixture::ORG, "public_key": fixture::APP_PUBLIC_KEY,
                   "permissions": {"blocking": "write"}, "events": []}),
        )
        .entry(
            json!({"kind": "token", "user": fixture::ALICE, "token": WITHOUT_USER_SCOPE,
                   "scopes": ["user:follow", "repo"]}),
        )
        .start()
        .await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            for (token, app_id) in [
                (APP_WITHOUT_BLOCKING, fixture::APP_ID),
                (APP_WITH_BLOCKING, BLOCKING_APP_ID),
            ] {
                let id = tx.next_id();
                tx.table_mut::<Tokens>().insert(Token {
                    id,
                    token: token.into(),
                    kind: TokenKind::User,
                    user_id: Some(fixture::ALICE_ID),
                    app_id: Some(app_id),
                    installation_id: None,
                    repo_ids: None,
                    permissions: BTreeMap::new(),
                    scopes: Vec::new(),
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

fn with(server: &TestServer, token: &str) -> GoGithub {
    GoGithub::new(server).with_token(token)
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

async fn blocked(client: &GoGithub) -> Value {
    body(&client.get("user/blocks").await, 200, "blocks")
}

#[tokio::test]
async fn a_user_blocks_checks_lists_and_unblocks_another_user() {
    // Given alice, who has blocked nobody
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);
    let bob = with(&server, fixture::BOB_TOKEN);
    assert_eq!(blocked(&alice).await, json!([]));
    assert_eq!(status(&alice, Method::GET, "user/blocks/bob").await, 404);

    // When she blocks bob and carol
    assert_eq!(status(&alice, Method::PUT, "user/blocks/carol").await, 204);
    assert_eq!(status(&alice, Method::PUT, "user/blocks/bob").await, 204);

    // Then the check finds each, in any case of the login, and her list holds both users
    assert_eq!(status(&alice, Method::GET, "user/blocks/bob").await, 204);
    assert_eq!(status(&alice, Method::GET, "user/blocks/BOB").await, 204);
    let list = blocked(&alice).await;
    assert_eq!(logins(&list), ["bob", "carol"]);
    assert_eq!(list[0]["id"], fixture::BOB_ID);
    assert_eq!(list[0]["type"], "User");
    let page = alice.get("user/blocks?per_page=1&page=2").await;
    assert_eq!(logins(&body(&page, 200, "page")), ["carol"]);

    // And a block has one direction: bob has not blocked alice
    assert_eq!(blocked(&bob).await, json!([]));
    assert_eq!(status(&bob, Method::GET, "user/blocks/alice").await, 404);

    // When she unblocks bob
    assert_eq!(status(&alice, Method::DELETE, "user/blocks/bob").await, 204);

    // Then only carol is blocked
    assert_eq!(status(&alice, Method::GET, "user/blocks/bob").await, 404);
    assert_eq!(logins(&blocked(&alice).await), ["carol"]);
}

#[tokio::test]
async fn blocking_twice_is_422_and_unblocking_twice_is_204() {
    // Given alice has blocked bob
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);
    assert_eq!(status(&alice, Method::PUT, "user/blocks/bob").await, 204);

    // When she blocks him again
    let again = alice.call(Method::PUT, "user/blocks/bob").await;

    // Then GitHub refuses with the message that clients match (the recorded answer in
    // pulpogato/pulpogato `testBlockUserFailed.yml`, travisbrown/octocrabby `src/lib.rs`), and
    // he is listed once
    assert_eq!(again.status.as_u16(), 422);
    let refusal = again.json();
    assert_eq!(refusal["message"], "Blocked user has already been blocked");
    assert!(refusal.get("errors").is_none(), "{refusal}");
    assert_eq!(logins(&blocked(&alice).await), ["bob"]);

    // When she unblocks him twice
    let first = status(&alice, Method::DELETE, "user/blocks/bob").await;
    let second = status(&alice, Method::DELETE, "user/blocks/bob").await;

    // Then both are 204
    assert_eq!((first, second), (204, 204));
    assert_eq!(blocked(&alice).await, json!([]));
}

#[tokio::test]
async fn blocking_an_unknown_account_is_404_and_blocking_oneself_is_422() {
    // Given alice
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);

    // When she checks, blocks and unblocks a login that no account has
    let check = status(&alice, Method::GET, "user/blocks/nobody-here").await;
    let block = status(&alice, Method::PUT, "user/blocks/nobody-here").await;
    let unblock = status(&alice, Method::DELETE, "user/blocks/nobody-here").await;

    // Then each is 404
    assert_eq!((check, block, unblock), (404, 404, 404));

    // When she blocks herself
    let own = alice.call(Method::PUT, "user/blocks/alice").await;

    // Then GitHub cannot block that user, which its docs answer with 422
    assert_eq!(own.status.as_u16(), 422);
    assert_eq!(own.json()["errors"][0]["field"], "username");
    assert_eq!(blocked(&alice).await, json!([]));
}

#[tokio::test]
async fn a_block_ends_the_follow_of_the_blocked_user_and_refuses_a_new_one() {
    // Given bob and carol follow alice, and alice follows bob
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);
    let bob = with(&server, fixture::BOB_TOKEN);
    let carol = with(&server, fixture::CAROL_TOKEN);
    for (client, login) in [(&bob, "alice"), (&carol, "alice"), (&alice, "bob")] {
        let path = format!("user/following/{login}");
        assert_eq!(status(client, Method::PUT, &path).await, 204);
    }

    // When alice blocks bob
    assert_eq!(status(&alice, Method::PUT, "user/blocks/bob").await, 204);

    // Then bob no longer follows her, as GitHub documents ("The user stops following you"),
    // and carol still does
    let followers = body(&alice.get("user/followers").await, 200, "followers");
    assert_eq!(logins(&followers), ["carol"]);
    assert_eq!(status(&bob, Method::GET, "user/following/alice").await, 404);
    let profile = body(&carol.get("users/alice").await, 200, "profile");
    assert_eq!(profile["followers"], 1);

    // And her own follow of bob stays, which the docs do not end
    assert_eq!(status(&alice, Method::GET, "user/following/bob").await, 204);

    // When bob follows her again
    let refused = bob.call(Method::PUT, "user/following/alice").await;

    // Then he cannot ("Follow you" is in the docs' list of what a blocked user cannot do)
    assert_eq!(refused.status.as_u16(), 422);
    assert_eq!(
        logins(&body(&alice.get("user/followers").await, 200, "f")),
        ["carol"]
    );

    // When alice unblocks him and he follows her
    assert_eq!(status(&alice, Method::DELETE, "user/blocks/bob").await, 204);
    let followed = status(&bob, Method::PUT, "user/following/alice").await;

    // Then the follow passes, and the unblock alone did not bring the old one back
    assert_eq!(followed, 204);
    let followers = body(&alice.get("user/followers").await, 200, "followers");
    assert_eq!(logins(&followers), ["bob", "carol"]);
}

#[tokio::test]
async fn a_classic_token_needs_the_user_scope_for_blocks() {
    // Given alice's classic token with `user:follow` and `repo` but not `user`
    let server = start().await;
    let narrow = with(&server, WITHOUT_USER_SCOPE);

    // When it lists, checks, blocks and unblocks
    let list = narrow.get("user/blocks").await;
    let check = narrow.get("user/blocks/bob").await;
    let block = narrow.call(Method::PUT, "user/blocks/bob").await;
    let unblock = narrow.call(Method::DELETE, "user/blocks/bob").await;

    // Then the reads are hidden and name the scope, as live `gh api -i user/blocks` and
    // `user/blocks/octocat` answer a token with `gist`, `read:org` and `repo` (2026-12-01),
    // and the writes are refused
    for read in [&list, &check] {
        assert_eq!(read.status.as_u16(), 404);
        assert_eq!(read.header("x-accepted-oauth-scopes"), "user");
    }
    for write in [&block, &unblock] {
        assert_eq!(write.status.as_u16(), 403);
        assert_eq!(write.header("x-accepted-oauth-scopes"), "user");
    }
    let alice = with(&server, fixture::ALICE_TOKEN);
    assert_eq!(blocked(&alice).await, json!([]));
}

#[tokio::test]
async fn an_app_user_token_needs_the_blocking_permission() {
    // Given alice's user token of an App that holds no blocking permission
    let server = start().await;
    let denied = with(&server, APP_WITHOUT_BLOCKING);
    let operations = [
        (Method::GET, "user/blocks", "blocking=read"),
        (Method::GET, "user/blocks/bob", "blocking=read"),
        (Method::PUT, "user/blocks/bob", "blocking=write"),
        (Method::DELETE, "user/blocks/bob", "blocking=write"),
    ];

    for (method, path, permission) in &operations {
        // When the token calls the operation
        let answer = denied.call(method.clone(), path).await;

        // Then GitHub answers 403 and names the permission it accepts
        assert_eq!(answer.status.as_u16(), 403, "{method} {path}");
        assert_eq!(
            answer.header("x-accepted-github-permissions"),
            *permission,
            "{method} {path}"
        );
    }

    // When a user token of an App with the permission blocks and lists
    let allowed = with(&server, APP_WITH_BLOCKING);
    let block = status(&allowed, Method::PUT, "user/blocks/bob").await;

    // Then they pass, and the write permission covers the read
    assert_eq!(block, 204);
    assert_eq!(logins(&blocked(&allowed).await), ["bob"]);
}

#[tokio::test]
async fn the_block_operations_ask_an_anonymous_caller_to_sign_in() {
    // Given no credentials
    let server = start().await;
    let anonymous = GoGithub::new(&server);

    // When the caller lists, checks, blocks and unblocks
    let list = status(&anonymous, Method::GET, "user/blocks").await;
    let check = status(&anonymous, Method::GET, "user/blocks/bob").await;
    let block = status(&anonymous, Method::PUT, "user/blocks/bob").await;
    let unblock = status(&anonymous, Method::DELETE, "user/blocks/bob").await;

    // Then each answers 401
    assert_eq!((list, check, block, unblock), (401, 401, 401, 401));
}

#[tokio::test]
async fn deleting_a_user_drops_the_blocks_that_name_them() {
    // Given alice has blocked carol and bob, and carol has blocked bob
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);
    let bob = with(&server, fixture::BOB_TOKEN);
    let carol = with(&server, fixture::CAROL_TOKEN);
    assert_eq!(status(&alice, Method::PUT, "user/blocks/carol").await, 204);
    assert_eq!(status(&alice, Method::PUT, "user/blocks/bob").await, 204);
    assert_eq!(status(&carol, Method::PUT, "user/blocks/bob").await, 204);
    assert_eq!(status(&bob, Method::PUT, "user/following/carol").await, 422);

    // When carol is deleted
    let deleted = server.admin(Method::DELETE, "user/carol", None).await;
    assert_eq!(deleted.status.as_u16(), 204);

    // Then alice's list holds only bob
    assert_eq!(logins(&blocked(&alice).await), ["bob"]);

    // And an account created with carol's login is not blocked and has blocked nobody
    let recreated = server
        .admin(
            Method::POST,
            "user",
            Some(&json!({"login": "carol", "tokens": [{"token": "ghp_carol_again"}]})),
        )
        .await;
    assert_eq!(recreated.status.as_u16(), 201, "{:?}", recreated.body);
    assert_eq!(status(&alice, Method::GET, "user/blocks/carol").await, 404);
    assert_eq!(blocked(&with(&server, "ghp_carol_again")).await, json!([]));
    assert_eq!(status(&bob, Method::PUT, "user/following/carol").await, 204);
}

#[tokio::test]
async fn the_admin_api_blocks_a_user_for_another() {
    // Given carol follows bob
    let server = start().await;
    let bob = with(&server, fixture::BOB_TOKEN);
    let carol = with(&server, fixture::CAROL_TOKEN);
    assert_eq!(status(&carol, Method::PUT, "user/following/bob").await, 204);
    let send = |entry: Value| {
        let server = &server;
        async move {
            server
                .admin(Method::POST, "user_block", Some(&entry))
                .await
                .status
                .as_u16()
        }
    };

    // When the admin API blocks carol for bob
    assert_eq!(send(json!({"user": "bob", "blocked": "carol"})).await, 201);

    // Then bob reads the block, and carol no longer follows him
    assert_eq!(logins(&blocked(&bob).await), ["carol"]);
    assert_eq!(body(&bob.get("user/followers").await, 200, "f"), json!([]));

    // When it blocks a user for themselves, or names an unknown login
    // Then both are refused
    assert_eq!(send(json!({"user": "bob", "blocked": "bob"})).await, 422);
    assert_eq!(send(json!({"user": "bob", "blocked": "nobody"})).await, 422);
}
