use std::collections::BTreeMap;

use http::header::{ACCEPT, HeaderValue};
use http::{HeaderMap, Method};
use hubdouble_model::{Clock, Timestamp, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, Delivery, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const STAR_APP_ID: i64 = 4010;
const STAR_INSTALLATION_ID: i64 = 5010;
const STAR_APP_SECRET: &str = "star-app-webhook-secret";
const ALICE_STAR_APP_TOKEN: &str = "ghu_alice_with_starring";
const ALICE_FIXTURE_APP_TOKEN: &str = "ghu_alice_without_starring";
const PLAIN_APP_ID: i64 = 4011;
const PLAIN_INSTALLATION_ID: i64 = 5011;
const ALICE_PLAIN_APP_TOKEN: &str = "ghu_alice_of_an_app_on_every_repository";
const ALICE_SCOPELESS_TOKEN: &str = "ghp_alice_without_scopes";
const ALICE_OAUTH_APP_TOKEN: &str = "gho_alice_without_scopes";
const ALICE_OAUTH_PUBLIC_REPO_TOKEN: &str = "gho_alice_with_only_public_repo";
const ALICE_NOTIFICATIONS_TOKEN: &str = "ghp_alice_with_only_notifications";
const ALICE_PUBLIC_REPO_TOKEN: &str = "ghp_alice_with_only_public_repo";
const PUBLIC_INSTALLATION_TOKEN: &str = "ghs_fixture_installation";
const DAY: i64 = 24 * 60 * 60;
const NOTHING: [Value; 0] = [];

const STAR_MEDIA: &str = "application/vnd.github.star+json";

fn token(kind: TokenKind, text: &str, app_id: Option<i64>, scopes: &[&str]) -> Token {
    Token {
        id: 0,
        token: text.into(),
        kind,
        user_id: Some(fixture::ALICE_ID),
        app_id,
        installation_id: None,
        repo_ids: None,
        permissions: BTreeMap::new(),
        scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
        expires_at: None,
        revoked: false,
        owner_seeded: true,
        created_at: Timestamp::SEED,
    }
}

async fn start() -> TestServer {
    start_with(Vec::new()).await
}

async fn start_with(entries: Vec<Value>) -> TestServer {
    let builder = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture();
    let server = entries
        .into_iter()
        .fold(builder, hubdouble_testkit::Builder::entry)
        .entry(
            json!({"kind": "app", "id": STAR_APP_ID, "slug": "star-app", "owner": fixture::ORG,
                   "public_key": fixture::APP_PUBLIC_KEY,
                   "webhook": {"url": format!("{{{{env \"{}\"}}}}", fixture::WEBHOOK_URL_ENV),
                               "secret": STAR_APP_SECRET},
                   "permissions": {"metadata": "read", "starring": "write"},
                   "events": ["star", "watch"]}),
        )
        .entry(
            json!({"kind": "installation", "id": STAR_INSTALLATION_ID, "app": "star-app",
                   "account": fixture::ORG, "repository_selection": "all",
                   "permissions": {"metadata": "read"}}),
        )
        .entry(
            json!({"kind": "app", "id": PLAIN_APP_ID, "slug": "plain-app", "owner": fixture::ORG,
                   "public_key": fixture::APP_PUBLIC_KEY,
                   "permissions": {"metadata": "read"}, "events": []}),
        )
        .entry(
            json!({"kind": "installation", "id": PLAIN_INSTALLATION_ID, "app": "plain-app",
                   "account": fixture::ORG, "repository_selection": "all",
                   "permissions": {"metadata": "read"}}),
        )
        .start()
        .await;
    let tokens = [
        token(
            TokenKind::User,
            ALICE_STAR_APP_TOKEN,
            Some(STAR_APP_ID),
            &[],
        ),
        token(
            TokenKind::User,
            ALICE_FIXTURE_APP_TOKEN,
            Some(fixture::APP_ID),
            &[],
        ),
        token(
            TokenKind::User,
            ALICE_PLAIN_APP_TOKEN,
            Some(PLAIN_APP_ID),
            &[],
        ),
        token(TokenKind::Personal, ALICE_SCOPELESS_TOKEN, None, &[]),
        token(TokenKind::User, ALICE_OAUTH_APP_TOKEN, None, &[]),
        token(
            TokenKind::User,
            ALICE_OAUTH_PUBLIC_REPO_TOKEN,
            None,
            &["public_repo"],
        ),
        token(
            TokenKind::Personal,
            ALICE_NOTIFICATIONS_TOKEN,
            None,
            &["notifications"],
        ),
        token(
            TokenKind::Personal,
            ALICE_PUBLIC_REPO_TOKEN,
            None,
            &["public_repo"],
        ),
        Token {
            user_id: None,
            installation_id: Some(fixture::INSTALLATION_ID),
            ..token(
                TokenKind::Installation,
                PUBLIC_INSTALLATION_TOKEN,
                Some(fixture::APP_ID),
                &[],
            )
        },
    ];
    server
        .server
        .services()
        .store
        .update(|tx| {
            for token in tokens {
                let id = tx.next_id();
                tx.table_mut::<Tokens>().insert(Token { id, ..token })?;
            }
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));
    server
}

fn as_user(server: &TestServer, token: &str) -> GoGithub {
    GoGithub::new(server).with_token(token)
}

fn ok(answer: &Answer, what: &str) -> Value {
    assert!(
        answer.status.is_success(),
        "{what}: {} {:?}",
        answer.status,
        answer.body
    );
    answer.json()
}

async fn list(client: &GoGithub, path: &str) -> Vec<Value> {
    ok(&client.get(path).await, path)
        .as_array()
        .cloned()
        .unwrap_or_default()
}

async fn timed(client: &GoGithub, path: &str) -> Vec<Value> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static(STAR_MEDIA));
    ok(&client.call_headers(Method::GET, path, headers).await, path)
        .as_array()
        .cloned()
        .unwrap_or_default()
}

async fn status(client: &GoGithub, method: Method, path: &str) -> u16 {
    client.call(method, path).await.status.as_u16()
}

fn logins(users: &[Value]) -> Vec<&str> {
    users.iter().filter_map(|u| u["login"].as_str()).collect()
}

fn full_names(repos: &[Value]) -> Vec<&str> {
    repos
        .iter()
        .filter_map(|r| r["full_name"].as_str())
        .collect()
}

fn events(deliveries: &[Delivery]) -> Vec<(String, String)> {
    deliveries
        .iter()
        .map(|d| {
            (
                d.header("x-github-event").to_owned(),
                d.json()["action"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_star_shows_in_every_star_read_and_an_unstar_removes_it() {
    // Given bob, who has not starred the public repository
    let server = start().await;
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let starred = "user/starred/acme/public";
    assert_eq!(status(&bob, Method::GET, starred).await, 404);

    // When he stars it
    server.clock.advance(90);
    let starred_at = json!(server.clock.now());
    assert_eq!(status(&bob, Method::PUT, starred).await, 204);

    // Then the check, his starred lists, the stargazers and the count show the star
    assert_eq!(status(&bob, Method::GET, starred).await, 204);
    let mine = list(&bob, "user/starred").await;
    assert_eq!(full_names(&mine), ["acme/public"]);
    for count in ["stargazers_count", "watchers_count", "watchers"] {
        assert_eq!(mine[0][count], 1, "{count}");
    }
    let mine = timed(&bob, "user/starred").await;
    assert_eq!(mine[0]["starred_at"], starred_at);
    assert_eq!(mine[0]["repo"]["full_name"], "acme/public");
    let his = timed(&GoGithub::new(&server), "users/bob/starred").await;
    assert_eq!(his[0]["starred_at"], starred_at);
    let stargazers = list(&alice, "repos/acme/public/stargazers").await;
    assert_eq!(logins(&stargazers), ["bob"]);
    let stargazers = timed(&alice, "repos/acme/public/stargazers").await;
    assert_eq!(stargazers[0]["starred_at"], starred_at);
    assert_eq!(stargazers[0]["user"]["login"], "bob");
    let count = ok(
        &GoGithub::new(&server)
            .get("repos/acme/public/stargazers/count")
            .await,
        "count",
    );
    assert_eq!(count, json!({"count": 1}));

    // When he unstars it
    assert_eq!(status(&bob, Method::DELETE, starred).await, 204);

    // Then no read shows it
    assert_eq!(status(&bob, Method::GET, starred).await, 404);
    assert_eq!(list(&bob, "user/starred").await, NOTHING);
    assert_eq!(list(&alice, "repos/acme/public/stargazers").await, NOTHING);
    let count = ok(
        &alice.get("repos/acme/public/stargazers/count").await,
        "count",
    );
    assert_eq!(count, json!({"count": 0}));
}

#[tokio::test]
async fn a_star_sends_star_created_and_watch_started_and_an_unstar_sends_star_deleted() {
    // Given an App installed on the org that subscribes to star and watch, and a repository
    // with one seeded open pull request, which GitHub counts as an open issue
    let server = start_with(vec![json!({"kind": "pull_request",
        "repository": "acme/public", "user": "alice", "title": "Ship the feature",
        "head": "feature", "base": "main"})])
    .await;
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let starred = "user/starred/acme/public";

    // When bob stars the repository twice and unstars it twice
    server.clock.advance(90);
    let starred_at = json!(server.clock.now());
    for method in [Method::PUT, Method::PUT, Method::DELETE, Method::DELETE] {
        assert_eq!(status(&bob, method, starred).await, 204);
    }

    // Then the App gets one delivery for each change, as GitHub documents the events
    let deliveries = server.deliveries_in_queue_order().await;
    let pair = |event: &str, action: &str| (event.to_owned(), action.to_owned());
    assert_eq!(
        events(&deliveries),
        [
            pair("star", "created"),
            pair("watch", "started"),
            pair("star", "deleted")
        ]
    );
    let [created, watch, deleted] = &deliveries[..] else {
        panic!("{deliveries:?}");
    };
    for delivery in &deliveries {
        assert!(delivery.signed_with(STAR_APP_SECRET));
        assert_eq!(
            delivery.header("x-github-hook-installation-target-type"),
            "integration"
        );
        let payload = delivery.json();
        assert_eq!(payload["sender"]["login"], "bob");
        assert_eq!(payload["repository"]["full_name"], "acme/public");
        assert_eq!(payload["repository"]["open_issues_count"], 1);
        assert_eq!(payload["organization"]["login"], "acme");
        assert_eq!(payload["installation"]["id"], STAR_INSTALLATION_ID);
    }
    assert_eq!(created.json()["starred_at"], starred_at);
    assert_eq!(created.json()["repository"]["stargazers_count"], 1);
    assert_eq!(watch.json()["repository"]["stargazers_count"], 1);
    assert_eq!(watch.json().get("starred_at"), None);
    assert_eq!(deleted.json()["starred_at"], Value::Null);
    assert_eq!(deleted.json()["repository"]["stargazers_count"], 0);
}

#[tokio::test]
async fn a_star_adds_a_watch_event_to_the_feeds_and_an_unstar_adds_nothing() {
    // Given bob starred and unstarred the public repository
    let server = start().await;
    let bob = as_user(&server, fixture::BOB_TOKEN);
    for method in [Method::PUT, Method::DELETE] {
        assert_eq!(status(&bob, method, "user/starred/acme/public").await, 204);
    }

    // When the repository's and bob's events are read
    let anonymous = GoGithub::new(&server);
    let repo = list(&anonymous, "repos/acme/public/events").await;
    let user = list(&anonymous, "users/bob/events/public").await;

    // Then each holds one WatchEvent with the action started, as GitHub records a star
    for feed in [&repo, &user] {
        let watches: Vec<&Value> = feed.iter().filter(|e| e["type"] == "WatchEvent").collect();
        assert_eq!(watches.len(), 1, "{feed:?}");
        assert_eq!(watches[0]["payload"], json!({"action": "started"}));
        assert_eq!(watches[0]["actor"]["login"], "bob");
        assert_eq!(watches[0]["repo"]["name"], "acme/public");
    }
    assert_eq!(repo.len(), 1);
}

#[tokio::test]
async fn the_stargazer_and_watcher_lists_are_for_collaborators_only() {
    // Given a public repository with a stargazer and a watcher
    let server = start().await;
    let bob = as_user(&server, fixture::BOB_TOKEN);
    assert_eq!(
        status(&bob, Method::PUT, "user/starred/acme/public").await,
        204
    );
    ok(
        &bob.call_json(
            Method::PUT,
            "repos/acme/public/subscription",
            &json!({"subscribed": true}),
        )
        .await,
        "subscribe",
    );

    for path in [
        "repos/acme/public/stargazers",
        "repos/acme/public/subscribers",
    ] {
        // When an anonymous caller, a user without a role, an org admin, the admin with a token
        // without scopes and an installation that covers the repository list it
        let anonymous = status(&GoGithub::new(&server), Method::GET, path).await;
        let outsider = status(&as_user(&server, fixture::CAROL_TOKEN), Method::GET, path).await;
        let admin = list(&as_user(&server, fixture::ALICE_TOKEN), path).await;
        let scopeless = list(&as_user(&server, ALICE_SCOPELESS_TOKEN), path).await;
        let installation = list(&as_user(&server, PUBLIC_INSTALLATION_TOKEN), path).await;

        // Then only the last three get the list, as GitHub limits it since July 2026: live
        // GitHub answers 401 to an anonymous caller and 404 to a user without a role
        assert_eq!(anonymous, 401, "{path}");
        assert_eq!(outsider, 404, "{path}");
        assert_eq!(logins(&admin), ["bob"], "{path}");
        assert_eq!(logins(&scopeless), ["bob"], "{path}");
        assert_eq!(logins(&installation), ["bob"], "{path}");
    }

    // And the lists of a private repository answer 404 to a caller who cannot see it
    for path in [
        "repos/acme/private/stargazers",
        "repos/acme/private/subscribers",
    ] {
        for client in [
            GoGithub::new(&server),
            as_user(&server, fixture::BOB_TOKEN),
            as_user(&server, PUBLIC_INSTALLATION_TOKEN),
        ] {
            assert_eq!(status(&client, Method::GET, path).await, 404, "{path}");
        }
        let collaborator = list(&as_user(&server, fixture::CAROL_TOKEN), path).await;
        assert_eq!(collaborator, NOTHING, "{path}");
    }
}

#[tokio::test]
async fn an_internal_repository_lists_its_stargazers_only_to_a_granted_role() {
    // Given an internal repository of the org, which every member can read
    let server = start_with(vec![json!({"kind": "repository", "owner": fixture::ORG,
        "name": "inside", "visibility": "internal", "files": {"README.md": "# inside\n"}})])
    .await;
    let member = as_user(&server, fixture::BOB_TOKEN);
    let admin = as_user(&server, fixture::ALICE_TOKEN);
    assert_eq!(status(&member, Method::GET, "repos/acme/inside").await, 200);

    for path in [
        "repos/acme/inside/stargazers",
        "repos/acme/inside/subscribers",
    ] {
        // When a member without a grant on it and an org admin list it
        let by_member = status(&member, Method::GET, path).await;
        let by_admin = status(&admin, Method::GET, path).await;

        // Then only the admin gets the list, as live GitHub answered 404 to a member with
        // pull access through internal visibility alone
        assert_eq!(by_member, 404, "{path}");
        assert_eq!(by_admin, 200, "{path}");
    }
}

#[tokio::test]
async fn starred_repositories_sort_by_star_time_and_hide_what_the_caller_cannot_see() {
    // Given alice starred the public repository and, a minute later, the private one
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    assert_eq!(
        status(&alice, Method::PUT, "user/starred/acme/public").await,
        204
    );
    server.clock.advance(60);
    assert_eq!(
        status(&alice, Method::PUT, "user/starred/acme/private").await,
        204
    );

    // When she lists her stars in both directions
    let newest_first = list(&alice, "user/starred").await;
    let oldest_first = list(&alice, "user/starred?sort=created&direction=asc").await;

    // Then the default order is newest first
    assert_eq!(full_names(&newest_first), ["acme/private", "acme/public"]);
    assert_eq!(full_names(&oldest_first), ["acme/public", "acme/private"]);
    assert_eq!(newest_first[0]["permissions"]["admin"], true);

    // And a caller who cannot see the private repository gets only the public one
    let anonymous = list(&GoGithub::new(&server), "users/alice/starred").await;
    let without_repo_scope = list(&as_user(&server, ALICE_PUBLIC_REPO_TOKEN), "user/starred").await;
    let carol = list(
        &as_user(&server, fixture::CAROL_TOKEN),
        "users/alice/starred",
    )
    .await;
    assert_eq!(full_names(&anonymous), ["acme/public"]);
    assert_eq!(full_names(&without_repo_scope), ["acme/public"]);
    // And another user gets only the public star, also a collaborator of the private
    // repository, as a live read of a user who starred a private repository showed
    assert_eq!(full_names(&carol), ["acme/public"]);

    // And alice's own list by login holds the private star, for a user token of an App that
    // covers the repository only with the starring permission, which GitHub waives for
    // public resources
    let own = list(&alice, "users/alice/starred").await;
    assert_eq!(full_names(&own), ["acme/private", "acme/public"]);
    let with = list(
        &as_user(&server, ALICE_STAR_APP_TOKEN),
        "users/alice/starred",
    )
    .await;
    let without = list(
        &as_user(&server, ALICE_PLAIN_APP_TOKEN),
        "users/alice/starred",
    )
    .await;
    assert_eq!(full_names(&with), ["acme/private", "acme/public"]);
    assert_eq!(full_names(&without), ["acme/public"]);
}

#[tokio::test]
async fn the_star_lists_stop_at_40_000_results() {
    // Given a collaborator of the public repository
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);

    for path in [
        "repos/acme/public/stargazers",
        "user/starred",
        "users/alice/starred",
    ] {
        // When page 400 and page 401 of 100 results are asked for
        let last = alice.get(&format!("{path}?per_page=100&page=400")).await;
        let past = alice.get(&format!("{path}?per_page=100&page=401")).await;

        // Then the first is an empty page and the second is refused, as live GitHub answers
        assert_eq!(ok(&last, path), json!([]), "{path}");
        assert_eq!(past.status.as_u16(), 422, "{path}: {:?}", past.body);
    }

    // And a page past the integer range gets the answer of this limit on the stargazer list
    // and the answer of every page list on the starred lists, as live GitHub orders them
    let limit = "https://docs.github.com/v3/#pagination";
    let overflow = "https://docs.github.com/rest/guides/using-pagination-in-the-rest-api";
    for (path, docs) in [
        ("repos/acme/public/stargazers", limit),
        ("user/starred", overflow),
        ("users/alice/starred", overflow),
    ] {
        let answer = alice
            .get(&format!("{path}?per_page=100&page=9223372036854775807"))
            .await;
        assert_eq!(answer.status.as_u16(), 422, "{path}: {:?}", answer.body);
        assert_eq!(answer.json()["documentation_url"], docs, "{path}");
    }
}

#[tokio::test]
async fn a_star_media_range_without_the_json_suffix_gets_star_times() {
    // Given bob starred the public repository
    let server = start().await;
    let bob = as_user(&server, fixture::BOB_TOKEN);
    assert_eq!(
        status(&bob, Method::PUT, "user/starred/acme/public").await,
        204
    );

    for range in [
        "application/vnd.github.v3.star",
        "application/vnd.github.v4.star+json",
    ] {
        // When he lists his stars with another spelling of the star media type
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static(range));
        let answer = bob.call_headers(Method::GET, "user/starred", headers).await;

        // Then the items carry the star time, as live GitHub answers that range
        let starred = ok(&answer, range);
        assert_eq!(starred[0]["repo"]["full_name"], "acme/public", "{range}");
        assert_eq!(
            starred[0]["starred_at"],
            json!(server.clock.now()),
            "{range}"
        );
    }
}

#[tokio::test]
async fn a_star_check_by_an_old_repository_name_redirects() {
    // Given the public repository was renamed
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let renamed = server
        .admin(
            Method::PATCH,
            "repos/acme/public",
            Some(&json!({"name": "renamed"})),
        )
        .await;
    assert!(renamed.status.is_success(), "{:?}", renamed.body);

    // When alice checks her star by the old name
    let answer = alice.get("user/starred/acme/public").await;

    // Then GitHub answers 301 to the same route with the new name, as live
    // `user/starred/docker/docker` redirects to `user/starred/moby/moby`
    assert_eq!(answer.status.as_u16(), 301, "{:?}", answer.body);
    assert_eq!(
        answer.header("location"),
        format!("{}/user/starred/acme/renamed", server.base)
    );
}

#[tokio::test]
async fn an_organization_login_has_empty_starred_and_watched_lists() {
    // Given the organization acme, which cannot star or watch, and GitHub's ghost user
    let server = start().await;
    let anonymous = GoGithub::new(&server);

    for login in ["acme", "ghost"] {
        // When its starred and watched repositories are listed
        let starred = list(&anonymous, &format!("users/{login}/starred")).await;
        let watched = list(&anonymous, &format!("users/{login}/subscriptions")).await;

        // Then both are empty lists, as live GitHub answers for the organization github and
        // for ghost
        assert_eq!(starred, NOTHING, "{login}");
        assert_eq!(watched, NOTHING, "{login}");
    }
}

#[tokio::test]
async fn the_star_history_groups_stars_by_weeks_that_start_on_sunday() {
    // Given a repository created on Thursday 2026-01-01, two stars at noon UTC of Sunday
    // 2026-01-11, and one at 00:40 UTC of Wednesday 2026-01-14, which live GitHub counts on the
    // Tuesday before, as it counted a star of 2017-10-11T00:40:42Z
    let server = start().await;
    let sunday = Timestamp::SEED.plus_seconds(10 * DAY);
    server.clock.set(sunday.plus_seconds(12 * 3600));
    for token in [fixture::ALICE_TOKEN, fixture::BOB_TOKEN] {
        let user = as_user(&server, token);
        assert_eq!(
            status(&user, Method::PUT, "user/starred/acme/public").await,
            204
        );
    }
    server.clock.set(sunday.plus_seconds(3 * DAY + 2442));
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    assert_eq!(
        status(&carol, Method::PUT, "user/starred/acme/public").await,
        204
    );

    // When an anonymous caller reads the history
    let anonymous = GoGithub::new(&server);
    let path = "repos/acme/public/stargazers/history";
    let weeks = list(&anonymous, path).await;

    // Then it lists every week back to the creation week, newest first, with zero weeks
    let week = |back: i64, days: [u32; 7]| {
        json!({"week": sunday.unix() - back * 7 * DAY, "total": days.iter().sum::<u32>(),
               "days": days})
    };
    assert_eq!(
        weeks,
        [
            week(0, [2, 0, 1, 0, 0, 0, 0]),
            week(1, [0; 7]),
            week(2, [0; 7])
        ]
    );

    // And it pages by week, with at most 100 pages, as live GitHub answers
    let paged = anonymous.get(&format!("{path}?per_page=1&page=2")).await;
    assert_eq!(ok(&paged, "page 2"), json!([week(1, [0; 7])]));
    assert!(paged.header("link").contains("page=3>; rel=\"last\""));
    let past = anonymous.get(&format!("{path}?page=101")).await;
    assert_eq!(past.status.as_u16(), 422, "{:?}", past.body);
}

#[tokio::test]
async fn a_repository_subscription_is_set_read_ignored_and_deleted_without_a_webhook() {
    // Given bob, who has no subscription to the public repository
    let server = start().await;
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let path = "repos/acme/public/subscription";
    assert_eq!(status(&bob, Method::GET, path).await, 404);

    // When he subscribes
    server.clock.advance(30);
    let created_at = json!(server.clock.now());
    let set = ok(
        &bob.call_json(Method::PUT, path, &json!({"subscribed": true}))
            .await,
        "subscribe",
    );

    // Then the subscription, the watchers and his watched repositories show it
    let api = format!("{}/repos/acme/public", server.base);
    assert_eq!(
        set,
        json!({"subscribed": true, "ignored": false, "reason": null, "created_at": created_at,
               "url": format!("{api}/subscription"), "repository_url": api})
    );
    assert_eq!(ok(&bob.get(path).await, "read"), set);
    let watchers = list(&alice, "repos/acme/public/subscribers").await;
    assert_eq!(logins(&watchers), ["bob"]);
    let watched = list(&bob, "user/subscriptions").await;
    assert_eq!(full_names(&watched), ["acme/public"]);

    // When he ignores the repository
    server.clock.advance(30);
    let ignored = ok(
        &bob.call_json(Method::PUT, path, &json!({"ignored": true}))
            .await,
        "ignore",
    );

    // Then he no longer watches it, and the subscription keeps its creation time
    assert_eq!(ignored["subscribed"], false);
    assert_eq!(ignored["ignored"], true);
    assert_eq!(ignored["created_at"], created_at);
    assert_eq!(list(&alice, "repos/acme/public/subscribers").await, NOTHING);
    assert_eq!(list(&bob, "user/subscriptions").await, NOTHING);

    // When he deletes the subscription, twice
    for _ in 0..2 {
        assert_eq!(status(&bob, Method::DELETE, path).await, 204);
    }

    // Then it is gone, and no change sent a webhook, as GitHub documents none
    assert_eq!(status(&bob, Method::GET, path).await, 404);
    assert_eq!(events(&server.deliveries_in_queue_order().await), []);
}

#[tokio::test]
async fn the_watched_repositories_of_another_user_are_always_empty() {
    // Given bob watches the public repository
    let server = start().await;
    let bob = as_user(&server, fixture::BOB_TOKEN);
    ok(
        &bob.call_json(
            Method::PUT,
            "repos/acme/public/subscription",
            &json!({"subscribed": true}),
        )
        .await,
        "subscribe",
    );

    // When anyone lists the repositories that a user watches
    let anonymous = GoGithub::new(&server);
    let watched = list(&anonymous, "users/bob/subscriptions").await;
    let own = list(&bob, "users/bob/subscriptions").await;
    let unknown = status(&anonymous, Method::GET, "users/nobody/subscriptions").await;

    // Then the list is empty, as GitHub answers since it deprecated the endpoint
    assert_eq!(watched, NOTHING);
    assert_eq!(own, NOTHING);
    assert_eq!(unknown, 404);
}

#[tokio::test]
async fn a_repository_the_caller_cannot_see_takes_no_star_and_no_subscription() {
    // Given bob, an org member without a role on the private repository
    let server = start().await;
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let anonymous = GoGithub::new(&server);

    for repo in ["acme/private", "acme/absent"] {
        // When he stars it, checks the star, or reads and sets a subscription
        let star = format!("user/starred/{repo}");
        let subscription = format!("repos/{repo}/subscription");
        let answers = [
            status(&bob, Method::PUT, &star).await,
            status(&bob, Method::GET, &star).await,
            status(&bob, Method::DELETE, &star).await,
            status(&bob, Method::GET, &subscription).await,
            bob.call_json(Method::PUT, &subscription, &json!({"subscribed": true}))
                .await
                .status
                .as_u16(),
            status(&bob, Method::DELETE, &subscription).await,
        ];

        // Then GitHub answers 404, as for a repository that does not exist
        assert_eq!(answers, [404; 6], "{repo}");
    }

    // And the repository reads answer 404 for a repository that does not exist
    for path in [
        "repos/acme/absent/stargazers",
        "repos/acme/absent/stargazers/count",
        "repos/acme/absent/stargazers/history",
        "repos/acme/absent/subscribers",
    ] {
        assert_eq!(status(&anonymous, Method::GET, path).await, 404, "{path}");
    }

    // And the count and the history of the private repository answer 404 to him
    for path in [
        "repos/acme/private/stargazers/count",
        "repos/acme/private/stargazers/history",
    ] {
        assert_eq!(status(&bob, Method::GET, path).await, 404, "{path}");
    }

    // And an anonymous caller is asked to sign in
    for (method, path) in [
        (Method::GET, "user/starred"),
        (Method::PUT, "user/starred/acme/public"),
        (Method::GET, "user/subscriptions"),
        (Method::GET, "repos/acme/public/subscription"),
    ] {
        assert_eq!(status(&anonymous, method, path).await, 401, "{path}");
    }
}

#[tokio::test]
async fn starring_needs_the_starring_permission_or_a_repository_scope() {
    // Given alice's user tokens of an App without and with the starring permission, and her
    // personal token without scopes
    let server = start().await;
    let without = as_user(&server, ALICE_FIXTURE_APP_TOKEN);
    let with = as_user(&server, ALICE_STAR_APP_TOKEN);
    let scopeless = as_user(&server, ALICE_SCOPELESS_TOKEN);
    let starred = "user/starred/acme/public";

    // When the token without the permission checks, adds and removes a star
    for (method, path, accepted) in [
        (Method::GET, starred, "starring=read"),
        (Method::PUT, starred, "starring=write"),
        (Method::DELETE, starred, "starring=write"),
    ] {
        let answer = without.call(method.clone(), path).await;

        // Then GitHub answers 403 and names the permission
        assert_eq!(answer.status.as_u16(), 403, "{method} {path}");
        assert_eq!(
            answer.header("x-accepted-github-permissions"),
            accepted,
            "{method} {path}"
        );
    }

    // When the token with the permission stars the repository
    assert_eq!(status(&with, Method::PUT, starred).await, 204);

    // Then the star is hers, and her token without scopes lists it but can neither check nor
    // remove it, as live GitHub accepts `public_repo` or `repo` there
    assert_eq!(
        full_names(&list(&with, "user/starred").await),
        ["acme/public"]
    );
    assert_eq!(
        full_names(&list(&scopeless, "user/starred").await),
        ["acme/public"]
    );
    for method in [Method::GET, Method::DELETE] {
        let refused = scopeless.call(method.clone(), starred).await;
        assert_eq!(refused.status.as_u16(), 403, "{method}: {:?}", refused.body);
        assert_eq!(
            refused.header("x-accepted-oauth-scopes"),
            "public_repo, repo",
            "{method}"
        );
    }
    assert_eq!(status(&with, Method::GET, starred).await, 204);

    // And a repository that her token without scopes cannot see answers 404 before the scope
    // is read
    for method in [Method::GET, Method::PUT, Method::DELETE] {
        let hidden = scopeless
            .call(method.clone(), "user/starred/acme/private")
            .await;
        assert_eq!(hidden.status.as_u16(), 404, "{method}");
    }
}

#[tokio::test]
async fn a_user_token_of_an_app_stars_only_where_the_app_is_installed() {
    // Given a public repository of carol, where the App with the starring permission is not
    // installed
    let server = start_with(vec![json!({"kind": "repository", "owner": "carol",
        "name": "notes", "visibility": "public", "files": {"README.md": "# notes\n"},
        "collaborators": [{"login": "alice", "permission": "read"}]})])
    .await;
    let app_token = as_user(&server, ALICE_STAR_APP_TOKEN);
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let starred = "user/starred/carol/notes";

    // When alice's user token of that App checks, adds and removes a star there
    for (method, accepted) in [
        (Method::GET, "metadata=read,starring=read"),
        (Method::PUT, "metadata=read,starring=write"),
        (Method::DELETE, "metadata=read,starring=write"),
    ] {
        let answer = app_token.call(method.clone(), starred).await;

        // Then it is refused, as the App holds the repository permission only where it is
        // installed
        assert_eq!(answer.status.as_u16(), 403, "{method}: {:?}", answer.body);
        assert_eq!(
            answer.header("x-accepted-github-permissions"),
            accepted,
            "{method}"
        );
    }

    // And her personal token stars it, and the App token stars a repository of the org that
    // the App is installed on
    assert_eq!(status(&alice, Method::PUT, starred).await, 204);
    assert_eq!(
        status(&app_token, Method::PUT, "user/starred/acme/public").await,
        204
    );

    // And alice, a collaborator of carol's repository, reads its stargazers and watchers with
    // her personal token but not with the App token, which reaches only what the App reaches
    for path in [
        "repos/carol/notes/stargazers",
        "repos/carol/notes/subscribers",
    ] {
        assert_eq!(status(&alice, Method::GET, path).await, 200, "{path}");
        assert_eq!(status(&app_token, Method::GET, path).await, 404, "{path}");
    }
}

#[tokio::test]
async fn the_own_lists_show_private_repositories_only_with_the_user_permission() {
    // Given alice starred and watches the public and the private repository
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    for repo in ["acme/public", "acme/private"] {
        assert_eq!(
            status(&alice, Method::PUT, &format!("user/starred/{repo}")).await,
            204
        );
        ok(
            &alice
                .call_json(
                    Method::PUT,
                    &format!("repos/{repo}/subscription"),
                    &json!({"subscribed": true}),
                )
                .await,
            "subscribe",
        );
        server.clock.advance(60);
    }

    // When she lists them with user tokens of two Apps that cover both repositories: one
    // without user permissions, and one with starring but without watching
    let plain = as_user(&server, ALICE_PLAIN_APP_TOKEN);
    let starring = as_user(&server, ALICE_STAR_APP_TOKEN);
    let plain_starred = list(&plain, "user/starred").await;
    let plain_watched = list(&plain, "user/subscriptions").await;
    let starring_starred = list(&starring, "user/starred").await;
    let starring_watched = list(&starring, "user/subscriptions").await;

    // Then a list without its permission holds only the public repository, as GitHub serves
    // these lists "if only public resources are requested"
    assert_eq!(full_names(&plain_starred), ["acme/public"]);
    assert_eq!(full_names(&plain_watched), ["acme/public"]);
    assert_eq!(
        full_names(&starring_starred),
        ["acme/private", "acme/public"]
    );
    assert_eq!(full_names(&starring_watched), ["acme/public"]);

    // And her personal token lists both
    let watched = list(&alice, "user/subscriptions").await;
    assert_eq!(full_names(&watched), ["acme/public", "acme/private"]);
}

#[tokio::test]
async fn a_subscription_needs_the_notifications_or_the_repo_scope() {
    // Given alice's personal token and her OAuth App token without scopes, and her personal
    // token with only the notifications scope
    let server = start().await;
    let scopeless = as_user(&server, ALICE_SCOPELESS_TOKEN);
    let oauth = as_user(&server, ALICE_OAUTH_APP_TOKEN);
    let notifications = as_user(&server, ALICE_NOTIFICATIONS_TOKEN);
    let path = "repos/acme/public/subscription";
    let body = json!({"subscribed": true});

    // When the tokens without scopes read, set and delete a subscription, and the OAuth App
    // token stars the repository
    let refused = [
        scopeless.call(Method::GET, path).await,
        scopeless.call_json(Method::PUT, path, &body).await,
        scopeless.call(Method::DELETE, path).await,
        oauth.call(Method::GET, path).await,
        oauth.call_json(Method::PUT, path, &body).await,
        oauth.call(Method::DELETE, path).await,
    ];
    let star = oauth.call(Method::PUT, "user/starred/acme/public").await;
    assert_eq!(star.status.as_u16(), 403, "{:?}", star.body);
    assert_eq!(star.header("x-accepted-oauth-scopes"), "public_repo, repo");

    // And a star on the private repository needs the repo scope, which public_repo does not
    // hold
    let private = as_user(&server, ALICE_OAUTH_PUBLIC_REPO_TOKEN)
        .call(Method::PUT, "user/starred/acme/private")
        .await;
    assert_eq!(private.status.as_u16(), 403, "{:?}", private.body);
    assert_eq!(private.header("x-accepted-oauth-scopes"), "repo");

    // Then GitHub answers 403 and names the scopes that live GitHub accepts
    for answer in refused {
        assert_eq!(answer.status.as_u16(), 403, "{:?}", answer.body);
        assert_eq!(
            answer.header("x-accepted-oauth-scopes"),
            "notifications, repo"
        );
    }

    // And the token with the notifications scope does all three
    let set = notifications.call_json(Method::PUT, path, &body).await;
    assert_eq!(set.status.as_u16(), 200, "{:?}", set.body);
    let read = notifications.get(path).await;
    assert_eq!(read.status.as_u16(), 200, "{:?}", read.body);
    assert_eq!(
        read.header("x-accepted-oauth-scopes"),
        "notifications, repo"
    );
    assert_eq!(status(&notifications, Method::DELETE, path).await, 204);
}

#[tokio::test]
async fn a_subscription_value_that_is_not_a_boolean_is_refused() {
    // Given bob, who has no subscription to the public repository
    let server = start().await;
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let path = "repos/acme/public/subscription";

    for body in [
        json!({"subscribed": "false"}),
        json!({"ignored": null}),
        json!([true, true]),
    ] {
        // When he sets one with a string or a null where the description has a boolean, or
        // with an array where it has an object
        let answer = bob.call_json(Method::PUT, path, &body).await;

        // Then the request is refused and nothing is stored
        assert_eq!(answer.status.as_u16(), 422, "{body}: {:?}", answer.body);
    }
    let absent = bob.get(path).await;
    assert_eq!(absent.status.as_u16(), 404);

    // And the answer for no subscription names the scopes of the operation, as live GitHub does
    assert_eq!(
        absent.header("x-accepted-oauth-scopes"),
        "notifications, repo"
    );
}

#[tokio::test]
async fn a_page_past_the_integer_range_is_refused() {
    // Given a collaborator of the public repository
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);

    for path in [
        "repos/acme/public/stargazers",
        "repos/acme/public/stargazers/history",
        "users/bob/subscriptions",
    ] {
        // When a page past i64::MAX results is asked for
        let answer = alice
            .get(&format!("{path}?per_page=30&page=9223372036854775807"))
            .await;

        // Then GitHub answers 422, as on every page list
        assert_eq!(answer.status.as_u16(), 422, "{path}: {:?}", answer.body);
    }
}

#[tokio::test]
async fn an_archived_repository_still_takes_a_star_and_a_subscription() {
    // Given the public repository is archived
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let archived = server
        .admin(
            Method::POST,
            "repository",
            Some(
                &json!({"owner": "acme", "name": "archive", "visibility": "public",
                         "archived": true}),
            ),
        )
        .await;
    assert!(archived.status.is_success(), "{:?}", archived.body);

    // When alice stars it and subscribes to it
    let star = status(&alice, Method::PUT, "user/starred/acme/archive").await;
    let subscription = alice
        .call_json(
            Method::PUT,
            "repos/acme/archive/subscription",
            &json!({"subscribed": true}),
        )
        .await;

    // Then both pass, as GitHub takes them on an archived repository
    assert_eq!(star, 204);
    assert_eq!(subscription.status.as_u16(), 200, "{:?}", subscription.body);
}

#[tokio::test]
async fn deleting_a_user_removes_the_stars_and_subscriptions_of_that_user() {
    // Given bob starred and watches the public repository
    let server = start().await;
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    assert_eq!(
        status(&bob, Method::PUT, "user/starred/acme/public").await,
        204
    );
    ok(
        &bob.call_json(
            Method::PUT,
            "repos/acme/public/subscription",
            &json!({"subscribed": true}),
        )
        .await,
        "subscribe",
    );

    // When bob is deleted
    let deleted = server.admin(Method::DELETE, "user/bob", None).await;
    assert_eq!(deleted.status.as_u16(), 204, "{:?}", deleted.body);

    // Then the repository has no stargazer and no watcher
    let count = ok(
        &alice.get("repos/acme/public/stargazers/count").await,
        "count",
    );
    assert_eq!(count, json!({"count": 0}));
    assert_eq!(list(&alice, "repos/acme/public/stargazers").await, NOTHING);
    assert_eq!(list(&alice, "repos/acme/public/subscribers").await, NOTHING);
}
