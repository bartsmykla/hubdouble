use std::collections::BTreeMap;

use http::{HeaderMap, Method, StatusCode};
use hubdouble_model::{Timestamp, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const WITHOUT_USER_SCOPE: &str = "ghp_alice_with_only_read_user";
const APP_WITHOUT_PROFILE: &str = "ghu_alice_without_the_profile_permission";
const APP_WITH_PROFILE: &str = "ghu_alice_with_the_profile_permission";
const PROFILE_APP_ID: i64 = 4060;

async fn start() -> TestServer {
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "app", "id": PROFILE_APP_ID, "slug": "profile-app",
                   "owner": fixture::ORG, "public_key": fixture::APP_PUBLIC_KEY,
                   "permissions": {"profile": "write"}, "events": []}),
        )
        .entry(
            json!({"kind": "token", "user": fixture::ALICE, "token": WITHOUT_USER_SCOPE,
                   "scopes": ["read:user", "repo"]}),
        )
        .start()
        .await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            for (token, app_id) in [
                (APP_WITHOUT_PROFILE, fixture::APP_ID),
                (APP_WITH_PROFILE, PROFILE_APP_ID),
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

async fn add(client: &GoGithub, urls: &[&str]) -> Answer {
    client
        .call_json(
            Method::POST,
            "user/social_accounts",
            &json!({ "account_urls": urls }),
        )
        .await
}

async fn remove(client: &GoGithub, urls: &[&str]) -> Answer {
    client
        .call_json(
            Method::DELETE,
            "user/social_accounts",
            &json!({ "account_urls": urls }),
        )
        .await
}

fn urls(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap_or_else(|| panic!("not a list: {list}"))
        .iter()
        .map(|a| a["url"].as_str().unwrap_or_default())
        .collect()
}

async fn own(client: &GoGithub) -> Value {
    body(&client.get("user/social_accounts").await, 200, "own list")
}

#[tokio::test]
async fn a_user_adds_lists_and_deletes_social_accounts() {
    // Given alice, who has no social accounts
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);
    let anonymous = GoGithub::new(&server);
    assert_eq!(own(&alice).await, json!([]));

    // When she adds the two links of the description's example
    let added = add(
        &alice,
        &[
            "https://facebook.com/GitHub",
            "https://www.youtube.com/@GitHub",
        ],
    )
    .await;

    // Then GitHub answers 201 with each link and the provider it reads from the link
    assert_eq!(
        body(&added, 201, "add"),
        json!([
            {"provider": "facebook", "url": "https://facebook.com/GitHub"},
            {"provider": "youtube", "url": "https://www.youtube.com/@GitHub"},
        ])
    );

    // And her list and the public list of her account hold both, in the order she added them
    assert_eq!(own(&alice).await, body(&added, 201, "add"));
    let public = anonymous.get("users/alice/social_accounts").await;
    assert_eq!(body(&public, 200, "public"), body(&added, 201, "add"));
    let page = alice
        .get("users/ALICE/social_accounts?per_page=1&page=2")
        .await;
    assert_eq!(
        urls(&body(&page, 200, "page")),
        ["https://www.youtube.com/@GitHub"]
    );

    // When she adds one more and deletes the first
    let more = add(&alice, &["https://twitter.com/github"]).await;
    assert_eq!(body(&more, 201, "more")[0]["provider"], "twitter");
    let deleted = remove(&alice, &["https://facebook.com/GitHub"]).await;

    // Then the deletion answers 204 and the other two stay
    assert_eq!(deleted.status.as_u16(), 204);
    assert_eq!(
        urls(&own(&alice).await),
        [
            "https://www.youtube.com/@GitHub",
            "https://twitter.com/github"
        ]
    );

    // And bob's list stays empty
    let bob = with(&server, fixture::BOB_TOKEN);
    assert_eq!(own(&bob).await, json!([]));
}

#[tokio::test]
async fn a_link_that_is_malformed_held_or_past_four_is_refused_and_adds_nothing() {
    // Given alice holds one link
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);
    let held = "https://mastodon.social/@alice";
    assert_eq!(add(&alice, &[held]).await.status.as_u16(), 201);

    // When she sends no list, a list that is not an array, a text that is no URL and a link
    // that she holds, each beside a good link
    let missing = alice
        .call_json(Method::POST, "user/social_accounts", &json!({}))
        .await;
    let scalar = alice
        .call_json(
            Method::POST,
            "user/social_accounts",
            &json!({"account_urls": "https://twitter.com/alice"}),
        )
        .await;
    let malformed = add(&alice, &["https://twitter.com/alice", "not a link"]).await;
    let other_scheme = add(&alice, &["ftp://example.com/alice"]).await;
    let no_authority = add(&alice, &["https:example.com/alice"]).await;
    let empty_authority = add(&alice, &["https:///example.com/alice"]).await;
    let backslash = add(&alice, &["https://\\example.com/alice"]).await;
    let inner_backslash = add(&alice, &["https://example.com/alice\\profile"]).await;
    let bad_escape = add(&alice, &["https://example.com/alice%ZZ"]).await;
    let outside_uri = add(&alice, &["https://example.com/alice<profile"]).await;
    let bracket_in_path = add(&alice, &["https://example.com/alice[profile"]).await;
    let bracket_in_userinfo = add(&alice, &["https://alice[work]@example.com/alice"]).await;
    let at_in_userinfo = add(&alice, &["https://alice@@example.com/alice"]).await;
    let two_fragments = add(&alice, &["https://example.com/alice#one#two"]).await;
    let control = add(&alice, &["https://twit\nter.com/alice"]).await;
    let again = add(&alice, &["https://twitter.com/alice", held]).await;

    // Then each answers 422, the description's status for a failed validation, as the
    // description asks for "Full URLs"
    for answer in [
        &missing,
        &scalar,
        &malformed,
        &other_scheme,
        &no_authority,
        &empty_authority,
        &backslash,
        &inner_backslash,
        &bad_escape,
        &outside_uri,
        &bracket_in_path,
        &bracket_in_userinfo,
        &at_in_userinfo,
        &two_fragments,
        &control,
        &again,
    ] {
        assert_eq!(answer.status.as_u16(), 422);
    }

    // And a body that fails the request schema has no `errors`, as GitHub answers this route
    // (google/go-github issue 3921)
    for answer in [&missing, &scalar] {
        assert!(answer.json().get("errors").is_none(), "{:?}", answer.json());
    }
    assert_eq!(malformed.json()["errors"][0]["code"], "invalid");
    assert_eq!(again.json()["errors"][0]["code"], "already_exists");
    assert_eq!(urls(&own(&alice).await), [held]);

    // When she adds links until her profile would hold five, which the docs do not allow
    // ("You can add up to four links to social accounts on your profile")
    let three = [
        "https://bsky.app/profile/alice.example",
        "https://npmjs.com/~alice",
        "https://alice.example",
    ];
    let over = add(
        &alice,
        &three
            .into_iter()
            .chain(["https://twitch.tv/alice"])
            .collect::<Vec<_>>(),
    )
    .await;

    // Then that is refused with a `custom` error that carries a message, as GitHub's docs say
    // of that code, and adds none, and four fit
    assert_eq!(over.status.as_u16(), 422);
    let error = &over.json()["errors"][0];
    assert_eq!(error["code"], "custom");
    assert!(error["message"].is_string(), "{error}");
    assert_eq!(urls(&own(&alice).await), [held]);
    assert_eq!(add(&alice, &three).await.status.as_u16(), 201);
    assert_eq!(own(&alice).await.as_array().map(Vec::len), Some(4));
    let fifth = add(&alice, &["https://twitch.tv/alice"]).await;
    assert_eq!(fifth.status.as_u16(), 422);
}

#[tokio::test]
async fn deleting_a_link_that_the_user_does_not_hold_is_404_and_deletes_none() {
    // Given alice holds two links and bob holds one
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);
    let bob = with(&server, fixture::BOB_TOKEN);
    let links = [
        "https://twitter.com/alice",
        "https://www.reddit.com/user/alice/",
    ];
    assert_eq!(add(&alice, &links).await.status.as_u16(), 201);
    assert_eq!(
        add(&bob, &["https://twitter.com/bob"])
            .await
            .status
            .as_u16(),
        201
    );

    // When she deletes one of hers together with bob's, one of hers with a text that is no
    // link, and then a list without a link
    let mixed = remove(&alice, &[links[0], "https://twitter.com/bob"]).await;
    let malformed = remove(&alice, &[links[0], "not a link"]).await;
    let missing = alice
        .call_json(Method::DELETE, "user/social_accounts", &json!({}))
        .await;

    // Then the first is 404, the others 422, as a POST of the same text answers, and nothing
    // is deleted
    assert_eq!(mixed.status.as_u16(), 404);
    assert_eq!(malformed.status.as_u16(), 422);
    assert_eq!(malformed.json()["errors"][0]["code"], "invalid");
    assert_eq!(missing.status.as_u16(), 422);
    assert_eq!(urls(&own(&alice).await), links);
    assert_eq!(urls(&own(&bob).await), ["https://twitter.com/bob"]);
}

#[tokio::test]
async fn the_twitter_username_and_a_twitter_link_are_kept_apart() {
    // Given alice sets a twitter username on her profile
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);
    let profile = alice
        .call_json(
            Method::PATCH,
            "user",
            &json!({"twitter_username": "alice_x"}),
        )
        .await;
    assert_eq!(
        body(&profile, 200, "profile")["twitter_username"],
        "alice_x"
    );

    // Then no social account appears, as live `users/gaearon` shows a profile and a list that
    // differ (2026-12-02)
    assert_eq!(own(&alice).await, json!([]));

    // When she adds a twitter link of another handle
    let added = add(&alice, &["https://x.com/alice_links"]).await;
    assert_eq!(body(&added, 201, "add")[0]["provider"], "twitter");

    // Then her profile keeps its twitter username
    let read = body(&alice.get("user").await, 200, "user");
    assert_eq!(read["twitter_username"], "alice_x");
}

#[tokio::test]
async fn the_public_list_answers_any_account_and_404_for_an_unknown_login() {
    // Given no credentials
    let server = start().await;
    let anonymous = GoGithub::new(&server);

    // When the caller lists the links of an organization, the ghost user and an unknown login
    let org = anonymous.get("users/acme/social_accounts").await;
    let ghost = anonymous.get("users/ghost/social_accounts").await;
    let unknown = anonymous.get("users/nobody-here/social_accounts").await;

    // Then the accounts answer an empty list, as live `users/github` and `users/ghost` do
    // (2026-12-02), and the unknown login is 404, as live `users/sarah_edo` is
    assert_eq!(body(&org, 200, "org"), json!([]));
    assert_eq!(body(&ghost, 200, "ghost"), json!([]));
    assert_eq!(unknown.status.as_u16(), 404);

    // And the operations of the authenticated user ask the caller to sign in
    let list = anonymous.get("user/social_accounts").await;
    let added = add(&anonymous, &["https://twitter.com/x"]).await;
    let deleted = remove(&anonymous, &["https://twitter.com/x"]).await;
    let statuses = [list, added, deleted].map(|a| a.status.as_u16());
    assert_eq!(statuses, [401, 401, 401]);
}

#[tokio::test]
async fn a_write_needs_the_user_scope_or_the_profile_permission() {
    // Given alice's classic token without `user`, and her user tokens of an App without and
    // with the profile permission
    let server = start().await;
    let narrow = with(&server, WITHOUT_USER_SCOPE);
    let denied = with(&server, APP_WITHOUT_PROFILE);
    let allowed = with(&server, APP_WITH_PROFILE);

    // When the classic token adds and deletes, and reads its list
    let classic = [
        add(&narrow, &["https://twitter.com/a"]).await,
        remove(&narrow, &["https://twitter.com/a"]).await,
    ];

    // Then the writes are refused with the scope that the docs name, and the read passes,
    // as the list needs no scope
    for answer in &classic {
        assert_eq!(answer.status.as_u16(), 403);
        assert_eq!(answer.header("x-accepted-oauth-scopes"), "user");
    }
    assert_eq!(own(&narrow).await, json!([]));

    // When the App user token without the permission writes
    for answer in [
        add(&denied, &["https://twitter.com/a"]).await,
        remove(&denied, &["https://twitter.com/a"]).await,
    ] {
        // Then GitHub answers 403 and names the permission
        assert_eq!(answer.status.as_u16(), 403);
        assert_eq!(
            answer.header("x-accepted-github-permissions"),
            "profile=write"
        );
    }

    // When the token of the App with the permission adds and deletes
    let added = add(&allowed, &["https://twitter.com/a"]).await;
    let deleted = remove(&allowed, &["https://twitter.com/a"]).await;

    // Then both pass
    assert_eq!(added.status.as_u16(), 201);
    assert_eq!(deleted.status.as_u16(), 204);
}

#[tokio::test]
async fn deleting_a_user_drops_their_social_accounts() {
    // Given carol holds a link
    let server = start().await;
    let carol = with(&server, fixture::CAROL_TOKEN);
    assert_eq!(
        add(&carol, &["https://twitter.com/carol"])
            .await
            .status
            .as_u16(),
        201
    );

    // When carol is deleted and an account is created with her login
    let deleted = server.admin(Method::DELETE, "user/carol", None).await;
    assert_eq!(deleted.status.as_u16(), 204);
    let recreated = server
        .admin(
            Method::POST,
            "user",
            Some(&json!({"login": "carol", "tokens": [{"token": "ghp_carol_again"}]})),
        )
        .await;
    assert_eq!(recreated.status.as_u16(), 201, "{:?}", recreated.body);

    // Then the new account holds no link, and can add the old one
    let again = with(&server, "ghp_carol_again");
    assert_eq!(own(&again).await, json!([]));
    let anonymous = GoGithub::new(&server);
    let public = anonymous.get("users/carol/social_accounts").await;
    assert_eq!(body(&public, 200, "public"), json!([]));
    let added = add(&again, &["https://twitter.com/carol"]).await;
    assert_eq!(added.status.as_u16(), 201);
}

#[tokio::test]
async fn the_admin_api_adds_a_social_account_to_a_profile() {
    // Given bob without links
    let server = start().await;
    let anonymous = GoGithub::new(&server);
    let send = |entry: Value| {
        let server = &server;
        async move {
            server
                .admin(Method::POST, "user_social_account", Some(&entry))
                .await
                .status
                .as_u16()
        }
    };

    // When the admin API adds a link to his profile, and the same link again
    let link = json!({"user": "bob", "url": "https://bsky.app/profile/bob.example"});
    assert_eq!(send(link.clone()).await, 201);
    assert_eq!(send(link).await, 201);

    // Then his public list holds it once, with the provider read from the link
    let public = anonymous.get("users/bob/social_accounts").await;
    assert_eq!(
        body(&public, 200, "public"),
        json!([{"provider": "bluesky", "url": "https://bsky.app/profile/bob.example"}])
    );

    // When it names a malformed link or an unknown user
    // Then both are refused
    assert_eq!(send(json!({"user": "bob", "url": "not a link"})).await, 422);
    assert_eq!(
        send(json!({"user": "nobody", "url": "https://x.com/n"})).await,
        422
    );
}

#[tokio::test]
async fn an_unchanged_list_answers_304_to_its_tag_and_a_changed_one_does_not() {
    // Given alice holds a link and reads her list
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);
    assert_eq!(
        add(&alice, &["https://x.com/alice"]).await.status.as_u16(),
        201
    );
    let first = alice.get("user/social_accounts").await;
    let tagged = || {
        let mut headers = HeaderMap::new();
        headers.insert("if-none-match", first.headers["etag"].clone());
        headers
    };

    // When she reads it again with its tag
    let again = alice
        .call_headers(Method::GET, "user/social_accounts", tagged())
        .await;

    // Then it is not modified, the 304 that the description lists for this read
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);
    assert!(again.body.is_empty());

    // When she adds a link and reads with the old tag
    assert_eq!(
        add(&alice, &["https://bsky.app/profile/alice.example"])
            .await
            .status
            .as_u16(),
        201
    );
    let changed = alice
        .call_headers(Method::GET, "user/social_accounts", tagged())
        .await;

    // Then the list answers in full
    assert_eq!(urls(&body(&changed, 200, "changed")).len(), 2);
}
