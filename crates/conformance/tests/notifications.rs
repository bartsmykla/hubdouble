use std::collections::BTreeMap;

use http::header::{HeaderValue, IF_MODIFIED_SINCE, IF_NONE_MATCH};
use http::{HeaderMap, Method};
use hubdouble_model::{Clock, Timestamp, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const DAVE_TOKEN: &str = "ghp_da7e000000000000000000000000000000000";
const ALICE_SCOPELESS_TOKEN: &str = "ghp_alice_without_scopes";
const CAROL_NOTIFICATIONS_TOKEN: &str = "ghp_carol_with_only_notifications";
const CAROL_OAUTH_SCOPELESS_TOKEN: &str = "gho_carol_without_scopes";
const CAROL_OAUTH_NOTIFICATIONS_TOKEN: &str = "gho_carol_with_only_notifications";
const ALICE_APP_TOKEN: &str = "ghu_alice_of_the_fixture_app";
const INSTALLATION_TOKEN: &str = "ghs_fixture_installation";
const NOTHING: [Value; 0] = [];

fn token(kind: TokenKind, text: &str, user_id: i64, scopes: &[&str]) -> Token {
    Token {
        id: 0,
        token: text.into(),
        kind,
        user_id: Some(user_id),
        app_id: None,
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
        .fixture()
        .entry(json!({"kind": "user", "login": "dave", "tokens": [{"token": DAVE_TOKEN}]}));
    let server = entries
        .into_iter()
        .fold(builder, hubdouble_testkit::Builder::entry)
        .start()
        .await;
    let tokens = [
        token(
            TokenKind::Personal,
            ALICE_SCOPELESS_TOKEN,
            fixture::ALICE_ID,
            &[],
        ),
        token(
            TokenKind::Personal,
            CAROL_NOTIFICATIONS_TOKEN,
            fixture::CAROL_ID,
            &["notifications"],
        ),
        token(
            TokenKind::User,
            CAROL_OAUTH_SCOPELESS_TOKEN,
            fixture::CAROL_ID,
            &[],
        ),
        token(
            TokenKind::User,
            CAROL_OAUTH_NOTIFICATIONS_TOKEN,
            fixture::CAROL_ID,
            &["notifications"],
        ),
        Token {
            app_id: Some(fixture::APP_ID),
            ..token(TokenKind::User, ALICE_APP_TOKEN, fixture::ALICE_ID, &[])
        },
        Token {
            user_id: None,
            app_id: Some(fixture::APP_ID),
            installation_id: Some(fixture::INSTALLATION_ID),
            ..token(TokenKind::Installation, INSTALLATION_TOKEN, 0, &[])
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

async fn status(client: &GoGithub, method: Method, path: &str) -> u16 {
    client.call(method, path).await.status.as_u16()
}

async fn watch(client: &GoGithub, repo: &str) {
    ok(
        &client
            .call_json(
                Method::PUT,
                &format!("repos/{repo}/subscription"),
                &json!({"subscribed": true}),
            )
            .await,
        "watch",
    );
}

async fn open_issue(client: &GoGithub, repo: &str, title: &str, body: &str) -> i64 {
    let issue = ok(
        &client
            .post(
                &format!("repos/{repo}/issues"),
                &json!({"title": title, "body": body}),
            )
            .await,
        "open an issue",
    );
    issue["number"].as_i64().unwrap_or_default()
}

async fn comment(client: &GoGithub, repo: &str, number: i64, body: &str) -> Value {
    ok(
        &client
            .post(
                &format!("repos/{repo}/issues/{number}/comments"),
                &json!({"body": body}),
            )
            .await,
        "comment",
    )
}

async fn seed_thread(server: &TestServer, thread: &Value) {
    let created = server
        .admin(Method::POST, "notification", Some(thread))
        .await;
    assert_eq!(created.status.as_u16(), 201, "{:?}", created.body);
}

fn release(title: &str) -> Value {
    json!({"type": "Release", "title": title,
           "url": format!("https://api.github.com/repos/acme/public/releases/tags/{title}")})
}

fn titles(threads: &[Value]) -> Vec<&str> {
    threads
        .iter()
        .filter_map(|t| t["subject"]["title"].as_str())
        .collect()
}

fn thread_path(thread: &Value) -> String {
    format!(
        "notifications/threads/{}",
        thread["id"].as_str().unwrap_or_default()
    )
}

#[tokio::test]
async fn an_issue_notifies_its_watchers_and_the_users_it_mentions_but_not_its_author() {
    // Given bob, who watches the public repository
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    watch(&bob, "acme/public").await;

    // When alice opens an issue that mentions carol
    server.clock.advance(60);
    let opened_at = json!(server.clock.now());
    let number = open_issue(&alice, "acme/public", "Fix the build", "cc @carol").await;

    // Then bob has an unread thread for it because he watches the repository
    let answer = bob.get("notifications").await;
    assert_eq!(answer.header("x-poll-interval"), "60");
    assert_eq!(
        answer.header("last-modified"),
        server.clock.now().http_date()
    );
    assert_eq!(
        answer.header("x-accepted-oauth-scopes"),
        "notifications, repo"
    );
    let threads = ok(&answer, "bob's notifications");
    let thread = &threads[0];
    let api = &server.base;
    let issue_url = format!("{api}/repos/acme/public/issues/{number}");
    let id = thread["id"].as_str().unwrap_or_default();
    assert!(!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
    assert_eq!(threads.as_array().map(Vec::len), Some(1));
    assert_eq!(thread["unread"], true);
    assert_eq!(thread["reason"], "subscribed");
    assert_eq!(thread["updated_at"], opened_at);
    assert_eq!(thread["last_read_at"], Value::Null);
    assert_eq!(
        thread["subject"],
        json!({"title": "Fix the build", "url": issue_url, "latest_comment_url": issue_url,
               "type": "Issue"})
    );
    assert_eq!(thread["repository"]["full_name"], "acme/public");
    assert_eq!(thread["repository"]["owner"]["login"], "acme");
    assert_eq!(thread["repository"]["private"], false);
    assert_eq!(
        thread["repository"].as_object().map(serde_json::Map::len),
        Some(46)
    );
    assert_eq!(thread["url"], format!("{api}/notifications/threads/{id}"));
    assert_eq!(
        thread["subscription_url"],
        format!("{api}/notifications/threads/{id}/subscription")
    );

    // And carol has one because the issue mentions her, and alice, its author, has none
    let hers = list(&carol, "notifications").await;
    assert_eq!(hers[0]["reason"], "mention");
    assert_eq!(titles(&hers), ["Fix the build"]);
    assert_eq!(list(&alice, "notifications?all=true").await, NOTHING);
}

#[tokio::test]
async fn a_comment_notifies_the_author_and_names_the_comment_as_the_latest() {
    // Given alice's issue, which bob watches through the repository
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let dave = as_user(&server, DAVE_TOKEN);
    watch(&bob, "acme/public").await;
    let number = open_issue(&alice, "acme/public", "Fix the build", "").await;

    // When dave comments on it a minute later
    server.clock.advance(60);
    let commented_at = json!(server.clock.now());
    let made = comment(&dave, "acme/public", number, "Same here").await;

    // Then alice has a thread as the author, with the comment as its latest
    let hers = list(&alice, "notifications").await;
    assert_eq!(hers[0]["reason"], "author");
    assert_eq!(hers[0]["updated_at"], commented_at);
    assert_eq!(hers[0]["subject"]["latest_comment_url"], made["url"]);

    // And bob's one thread moved to the comment, and dave, who commented, has none
    let his = list(&bob, "notifications").await;
    assert_eq!(his.len(), 1);
    assert_eq!(his[0]["updated_at"], commented_at);
    assert_eq!(his[0]["subject"]["latest_comment_url"], made["url"]);
    assert_eq!(list(&dave, "notifications?all=true").await, NOTHING);

    // When alice answers
    server.clock.advance(60);
    comment(&alice, "acme/public", number, "Thanks").await;

    // Then dave has a thread because he commented
    let his = list(&dave, "notifications").await;
    assert_eq!(his[0]["reason"], "comment");
}

#[tokio::test]
async fn an_assignment_and_a_state_change_give_their_reasons() {
    // Given alice's issue in a repository that bob can write to
    let server = start_with(vec![json!({"kind": "repository", "owner": "acme",
        "name": "tools", "visibility": "public",
        "collaborators": [{"login": "bob", "permission": "write"}]})])
    .await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let number = open_issue(&alice, "acme/tools", "Fix the build", "").await;
    let issue = format!("repos/acme/tools/issues/{number}");

    let carol = as_user(&server, fixture::CAROL_TOKEN);
    watch(&carol, "acme/tools").await;

    // When alice assigns bob
    ok(
        &alice
            .call_json(Method::PATCH, &issue, &json!({"assignees": ["bob"]}))
            .await,
        "assign",
    );

    // Then bob has a thread because he was assigned, and carol, who only watches, has none
    let his = list(&bob, "notifications").await;
    assert_eq!(his[0]["reason"], "assign");
    assert_eq!(list(&carol, "notifications").await, NOTHING);

    // And a mention of bob keeps that reason, as an assignment takes priority on GitHub
    server.clock.advance(60);
    comment(&alice, "acme/tools", number, "@bob please look").await;
    let his = list(&bob, "notifications").await;
    assert_eq!(his[0]["reason"], "assign");
    assert_eq!(his[0]["updated_at"], json!(server.clock.now()));
    assert_eq!(status(&carol, Method::PUT, "notifications").await, 205);

    // When bob closes the issue
    ok(
        &bob.call_json(Method::PATCH, &issue, &json!({"state": "closed"}))
            .await,
        "close",
    );

    // Then alice, the author, has a thread, and bob has no new one for his own change
    let hers = list(&alice, "notifications").await;
    assert_eq!(hers[0]["reason"], "author");
    let his = list(&bob, "notifications").await;
    assert_eq!(his[0]["reason"], "assign");

    // And bob's subscription has the reason of his own state change, as live GitHub shows
    let subscription = ok(
        &bob.get(&format!("{}/subscription", thread_path(&his[0])))
            .await,
        "subscription",
    );
    assert_eq!(subscription["reason"], "state_change");
    assert_eq!(list(&bob, "notifications").await.len(), 1);
    let watched = list(&carol, "notifications").await;
    assert_eq!(watched[0]["reason"], "subscribed");
}

#[tokio::test]
async fn a_pull_request_notifies_a_watcher_with_a_pull_request_subject() {
    // Given bob, who watches the public repository
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    watch(&bob, "acme/public").await;

    // When alice opens a pull request
    let pull = ok(
        &alice
            .post(
                "repos/acme/public/pulls",
                &json!({"title": "Add the feature", "head": "feature", "base": "main"}),
            )
            .await,
        "open a pull request",
    );

    // Then bob's thread names the pull request
    let his = list(&bob, "notifications").await;
    assert_eq!(his[0]["subject"]["type"], "PullRequest");
    assert_eq!(his[0]["subject"]["title"], "Add the feature");
    assert_eq!(his[0]["subject"]["url"], pull["url"]);
    assert_eq!(his[0]["reason"], "subscribed");
}

#[tokio::test]
async fn a_thread_is_read_then_unread_again_and_done() {
    // Given bob's unread thread for alice's issue
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    watch(&bob, "acme/public").await;
    let number = open_issue(&alice, "acme/public", "Fix the build", "").await;
    let listed = list(&bob, "notifications").await;
    let path = thread_path(&listed[0]);
    let one = bob.get(&path).await;
    assert_eq!(one.header("x-poll-interval"), "60");
    assert_eq!(ok(&one, "the thread"), listed[0]);

    // When bob marks it as read
    server.clock.advance(60);
    let read_at = json!(server.clock.now());
    let marked = bob.call(Method::PATCH, &path).await;

    // Then GitHub answers 205, and only the list of all notifications shows the thread
    assert_eq!(marked.status.as_u16(), 205, "{:?}", marked.body);
    assert!(marked.body.is_empty());
    assert_eq!(list(&bob, "notifications").await, NOTHING);
    let all = list(&bob, "notifications?all=true").await;
    assert_eq!(all[0]["unread"], false);
    assert_eq!(all[0]["last_read_at"], read_at);

    // And the thread by its ID is read too, without the time, as live GitHub answers
    let one = ok(&bob.get(&path).await, "the read thread");
    assert_eq!(one["unread"], false);
    assert_eq!(one["last_read_at"], Value::Null);

    // When alice comments
    server.clock.advance(60);
    comment(&alice, "acme/public", number, "Any news?").await;

    // Then the same thread is unread again and keeps the time it was read at
    let again = list(&bob, "notifications").await;
    assert_eq!(again[0]["id"], listed[0]["id"]);
    assert_eq!(again[0]["unread"], true);
    assert_eq!(again[0]["last_read_at"], read_at);

    // When bob marks it as done
    assert_eq!(status(&bob, Method::DELETE, &path).await, 204);

    // Then it is read, and the done filter alone decides whether a list of all shows it
    assert_eq!(list(&bob, "notifications").await, NOTHING);
    assert_eq!(list(&bob, "notifications?is_done=true").await, NOTHING);
    assert_eq!(list(&bob, "notifications?all=true").await.len(), 1);
    assert_eq!(
        list(&bob, "notifications?all=true&is_done=true")
            .await
            .len(),
        1
    );
    assert_eq!(
        list(&bob, "notifications?all=true&is_done=false").await,
        NOTHING
    );

    // And marking all as unread leaves the done thread read
    let unread = bob
        .call_json(Method::PUT, "notifications", &json!({"read": false}))
        .await;
    assert_eq!(unread.status.as_u16(), 205, "{:?}", unread.body);
    assert_eq!(list(&bob, "notifications?is_done=true").await, NOTHING);
    let kept = list(&bob, "notifications?all=true&is_done=true").await;
    assert_eq!(kept[0]["unread"], false);

    // When alice comments once more
    comment(&alice, "acme/public", number, "Ping").await;

    // Then the thread is back in the inbox
    let back = list(&bob, "notifications?is_done=false").await;
    assert_eq!(back[0]["id"], listed[0]["id"]);
}

#[tokio::test]
async fn marking_all_as_read_keeps_what_was_updated_after_last_read_at() {
    // Given carol's threads for an older issue in the public repository and a newer one in the
    // private repository
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    open_issue(&alice, "acme/public", "Older", "@carol").await;
    let between = json!(server.clock.now().plus_seconds(30));
    server.clock.advance(60);
    open_issue(&alice, "acme/private", "Newer", "@carol").await;
    assert_eq!(
        titles(&list(&carol, "notifications").await),
        ["Newer", "Older"]
    );

    // When carol marks all as read up to a time between the two
    let marked = carol
        .call_json(
            Method::PUT,
            "notifications",
            &json!({"last_read_at": between, "read": true}),
        )
        .await;

    // Then GitHub answers 205 and the newer thread is still unread
    assert_eq!(marked.status.as_u16(), 205, "{:?}", marked.body);
    assert_eq!(titles(&list(&carol, "notifications").await), ["Newer"]);

    // When carol marks the public repository as read, which holds no unread thread
    let marked = carol
        .call(Method::PUT, "repos/acme/public/notifications")
        .await;

    // Then the thread of the private repository is still unread
    assert_eq!(marked.status.as_u16(), 205, "{:?}", marked.body);
    assert_eq!(titles(&list(&carol, "notifications").await), ["Newer"]);

    // When carol marks the private repository as read
    let marked = carol
        .call_json(
            Method::PUT,
            "repos/acme/private/notifications",
            &json!({"read": "not a field of this route"}),
        )
        .await;

    // Then no thread is unread
    assert_eq!(marked.status.as_u16(), 205, "{:?}", marked.body);
    assert_eq!(list(&carol, "notifications").await, NOTHING);
    assert_eq!(list(&carol, "notifications?all=true").await.len(), 2);

    // When carol marks all as unread
    let unread = carol
        .call_json(Method::PUT, "notifications", &json!({"read": false}))
        .await;

    // Then both threads are unread again
    assert_eq!(unread.status.as_u16(), 205, "{:?}", unread.body);
    assert_eq!(list(&carol, "notifications").await.len(), 2);

    // And a last_read_at that is no timestamp is refused
    for body in [
        json!({"last_read_at": "soon"}),
        json!({"last_read_at": 5}),
        json!({"last_read_at": "Nov 31 2025"}),
        json!({"last_read_at": "2026-01-01"}),
        json!({"last_read_at": "2026-02-30T00:00:00Z"}),
        json!({"last_read_at": "2026-01-02T00:00:00+00:60"}),
        json!({"last_read_at": "2026-01-02T00:00:00"}),
        json!({"last_read_at": "2026-01-02T12:34:60Z"}),
        json!({"read": "no"}),
        json!({"read": null}),
    ] {
        let refused = carol.call_json(Method::PUT, "notifications", &body).await;
        assert_eq!(refused.status.as_u16(), 422, "{:?}", refused.body);
    }
}

#[tokio::test]
async fn a_repository_list_holds_only_the_threads_of_that_repository() {
    // Given carol's threads in the public and in the private repository
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    open_issue(&alice, "acme/public", "In public", "@carol").await;
    open_issue(&alice, "acme/private", "In private", "@carol").await;

    // When carol lists the notifications of each repository
    let public = carol.get("repos/acme/public/notifications").await;
    let private = list(&carol, "repos/acme/private/notifications").await;

    // Then each list holds its own thread
    assert_eq!(public.header("x-poll-interval"), "60");
    let public = ok(&public, "public");
    assert_eq!(public[0]["subject"]["title"], "In public");
    assert_eq!(public.as_array().map(Vec::len), Some(1));
    assert_eq!(titles(&private), ["In private"]);
    assert_eq!(private[0]["repository"]["private"], true);

    // And a repository that the caller cannot see is not found
    let dave = as_user(&server, DAVE_TOKEN);
    assert_eq!(
        status(&dave, Method::GET, "repos/acme/private/notifications").await,
        404
    );
    assert_eq!(
        status(&dave, Method::PUT, "repos/acme/private/notifications").await,
        404
    );
}

#[tokio::test]
async fn a_thread_subscription_is_absent_for_a_watcher_then_set_ignored_and_deleted() {
    // Given bob's thread, which he has only because he watches the repository
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    watch(&bob, "acme/public").await;
    let number = open_issue(&alice, "acme/public", "Fix the build", "").await;
    let listed = list(&bob, "notifications").await;
    let thread = thread_path(&listed[0]);
    let path = format!("{thread}/subscription");

    // Then the thread has no subscription, as live GitHub answers for such a thread
    assert_eq!(status(&bob, Method::GET, &path).await, 404);

    // When bob subscribes to the thread
    server.clock.advance(30);
    let created_at = json!(server.clock.now());
    let set = ok(
        &bob.call_json(Method::PUT, &path, &json!({"ignored": false}))
            .await,
        "subscribe",
    );

    // Then the subscription names the thread
    let api = &server.base;
    assert_eq!(
        set,
        json!({"subscribed": true, "ignored": false, "reason": "manual",
               "created_at": created_at, "url": format!("{api}/{path}"),
               "thread_url": format!("{api}/{thread}")})
    );
    assert_eq!(ok(&bob.get(&path).await, "read"), set);

    // When bob ignores the thread and alice comments
    let ignored = ok(
        &bob.call_json(Method::PUT, &path, &json!({"ignored": true}))
            .await,
        "ignore",
    );
    assert_eq!(ignored["subscribed"], false);
    assert_eq!(ignored["ignored"], true);
    assert_eq!(ignored["created_at"], created_at);
    assert_eq!(status(&bob, Method::PATCH, &thread).await, 205);
    server.clock.advance(30);
    comment(&alice, "acme/public", number, "Any news?").await;

    // Then bob gets no notification, though he watches the repository
    assert_eq!(list(&bob, "notifications").await, NOTHING);

    // When alice mentions him
    comment(&alice, "acme/public", number, "@bob please look").await;

    // Then the thread notifies him again, as a mention ends the ignoring
    let his = list(&bob, "notifications").await;
    assert_eq!(his[0]["reason"], "mention");
    assert_eq!(ok(&bob.get(&path).await, "read")["ignored"], false);

    // When bob deletes the subscription
    assert_eq!(status(&bob, Method::DELETE, &path).await, 204);

    // Then it is gone, and a wrong body type is refused
    assert_eq!(status(&bob, Method::GET, &path).await, 404);

    // And he still gets the thread's notifications as a watcher of the repository, as the
    // docs of the delete say
    assert_eq!(status(&bob, Method::PATCH, &thread).await, 205);
    server.clock.advance(30);
    comment(&alice, "acme/public", number, "Still open").await;
    let watched = list(&bob, "notifications").await;
    assert_eq!(watched[0]["reason"], "subscribed");
    let refused = bob
        .call_json(Method::PUT, &path, &json!({"ignored": "yes"}))
        .await;
    assert_eq!(refused.status.as_u16(), 422, "{:?}", refused.body);
}

#[tokio::test]
async fn the_author_of_a_seeded_pull_request_is_notified_until_the_subscription_is_deleted() {
    // Given alice's seeded pull request, which no recorded event opened
    let server = start_with(vec![json!({"kind": "pull_request",
        "repository": "acme/public", "user": "alice", "title": "Add the feature",
        "head": "feature", "base": "main"})])
    .await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);

    // When bob comments on it
    comment(&bob, "acme/public", 1, "Looks good").await;

    // Then alice is notified as its author, and her subscription says so
    let hers = list(&alice, "notifications").await;
    assert_eq!(hers[0]["reason"], "author");
    assert_eq!(hers[0]["subject"]["type"], "PullRequest");
    let thread = thread_path(&hers[0]);
    let path = format!("{thread}/subscription");
    assert_eq!(ok(&alice.get(&path).await, "read")["reason"], "author");

    // When alice deletes the subscription, reads the thread, and bob comments again
    assert_eq!(status(&alice, Method::DELETE, &path).await, 204);
    assert_eq!(status(&alice, Method::PATCH, &thread).await, 205);
    comment(&bob, "acme/public", 1, "One more thing").await;

    // Then she is not notified, though she is still the author
    assert_eq!(list(&alice, "notifications").await, NOTHING);
    assert_eq!(status(&alice, Method::GET, &path).await, 404);

    // When bob mentions her
    comment(&bob, "acme/public", 1, "@alice what do you think?").await;

    // Then the mention notifies her and subscribes her again
    let hers = list(&alice, "notifications").await;
    assert_eq!(hers[0]["reason"], "mention");
    assert_eq!(ok(&alice.get(&path).await, "read")["reason"], "mention");
}

#[tokio::test]
async fn a_subscription_change_after_an_event_does_not_change_who_the_event_notified() {
    // Given bob, who watches the public repository when alice opens the first issue
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    watch(&bob, "acme/public").await;
    open_issue(&alice, "acme/public", "While bob watched", "").await;

    // When bob stops watching, carol starts, and alice opens a second issue
    assert_eq!(
        status(&bob, Method::DELETE, "repos/acme/public/subscription").await,
        204
    );
    watch(&carol, "acme/public").await;
    open_issue(&alice, "acme/public", "While carol watched", "").await;

    // Then each has the issue that was opened while that user watched
    assert_eq!(
        titles(&list(&bob, "notifications").await),
        ["While bob watched"]
    );
    assert_eq!(
        titles(&list(&carol, "notifications").await),
        ["While carol watched"]
    );
}

#[tokio::test]
async fn an_ignored_repository_and_a_repository_out_of_sight_notify_nobody() {
    // Given bob, who ignores the public repository, and dave, who cannot see the private one
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    let dave = as_user(&server, DAVE_TOKEN);
    ok(
        &bob.call_json(
            Method::PUT,
            "repos/acme/public/subscription",
            &json!({"ignored": true}),
        )
        .await,
        "ignore",
    );

    // When alice mentions bob in the public repository, and dave and carol in the private one
    open_issue(&alice, "acme/public", "For bob", "@bob").await;
    open_issue(&alice, "acme/private", "For two", "@dave and @carol").await;

    // Then only carol, a collaborator of the private repository, is notified
    assert_eq!(list(&bob, "notifications?all=true").await, NOTHING);
    assert_eq!(list(&dave, "notifications?all=true").await, NOTHING);
    assert_eq!(titles(&list(&carol, "notifications").await), ["For two"]);
}

#[tokio::test]
async fn the_filters_read_participation_times_and_booleans_as_github_does() {
    // Given bob with a thread he participates in and, a minute later, one he only watches
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    watch(&bob, "acme/public").await;
    open_issue(&alice, "acme/public", "Mentioned", "@bob").await;
    let first = server.clock.now();
    server.clock.advance(60);
    open_issue(&alice, "acme/public", "Watched", "").await;
    let second = server.clock.now();

    // Then the list is newest first, and participating leaves out the watched thread
    let all = list(&bob, "notifications").await;
    assert_eq!(titles(&all), ["Watched", "Mentioned"]);
    for query in ["participating=true", "participating=1", "participating=yes"] {
        let threads = list(&bob, &format!("notifications?{query}")).await;
        assert_eq!(titles(&threads), ["Mentioned"], "{query}");
    }
    for query in ["participating=false", "participating=0", "participating="] {
        let threads = list(&bob, &format!("notifications?{query}")).await;
        assert_eq!(threads.len(), 2, "{query}");
    }

    // And since keeps what was updated after it, and before what was updated earlier
    let since = list(&bob, &format!("notifications?since={first}")).await;
    assert_eq!(titles(&since), ["Watched"]);
    let since = list(&bob, &format!("notifications?since={second}")).await;
    assert_eq!(since, NOTHING);
    let before = list(&bob, &format!("notifications?before={second}")).await;
    assert_eq!(titles(&before), ["Mentioned"]);
    let none = list(&bob, &format!("notifications?before={first}")).await;
    assert_eq!(none, NOTHING);

    // And all reads every value but GitHub's false values as true
    assert_eq!(status(&bob, Method::PUT, "notifications").await, 205);
    for (query, expected) in [
        ("all=true", 2),
        ("all=1", 2),
        ("all=garbage", 2),
        ("all=false", 0),
        ("all=0", 0),
        ("all=", 0),
    ] {
        let threads = list(&bob, &format!("notifications?{query}")).await;
        assert_eq!(threads.len(), expected, "{query}");
    }

    // And a time that GitHub cannot read is refused, on both lists
    for path in ["notifications", "repos/acme/public/notifications"] {
        for query in ["since=garbage", "before=garbage", "since=1796133600"] {
            let refused = bob.get(&format!("{path}?{query}")).await;
            assert_eq!(refused.status.as_u16(), 422, "{path}?{query}");
            assert_eq!(
                refused.header("x-accepted-oauth-scopes"),
                "notifications, repo"
            );
        }
    }
}

#[tokio::test]
async fn a_list_holds_at_most_fifty_threads_a_page_and_answers_304_only_to_its_etag() {
    // Given bob with 51 seeded threads in the public repository
    let entries = (0..51)
        .map(|n| {
            json!({"kind": "notification", "user": "bob", "repository": "acme/public",
                   "subject": release(&format!("v{n}"))})
        })
        .collect();
    let server = start_with(entries).await;
    let bob = as_user(&server, fixture::BOB_TOKEN);

    // When bob asks for 100 a page, on both lists
    for path in ["notifications", "repos/acme/public/notifications"] {
        let page = bob.get(&format!("{path}?per_page=100")).await;

        // Then the page holds 50 and links the second page, as live GitHub does
        let threads = ok(&page, path);
        assert_eq!(threads.as_array().map(Vec::len), Some(50), "{path}");
        assert!(page.header("link").contains("rel=\"next\""), "{path}");
        let rest = list(&bob, &format!("{path}?per_page=100&page=2")).await;
        assert_eq!(rest.len(), 1, "{path}");
        let past = bob.get(&format!("{path}?per_page=100&page=3")).await;
        assert_eq!(ok(&past, path), json!([]), "{path}");
        assert_eq!(past.header("last-modified"), "", "{path}");
        assert!(past.header("link").contains("rel=\"last\""), "{path}");
        let none = bob
            .get(&format!("{path}?since=2099-12-01T00:00:00Z&page=2"))
            .await;
        assert_eq!(ok(&none, path), json!([]), "{path}");
        assert_eq!(none.header("link"), "", "{path}");
        let default = list(&bob, path).await;
        assert_eq!(default.len(), 50, "{path}");
    }

    // When bob polls with the time of the newest thread, and with the list's ETag
    let first = bob.get("notifications").await;
    let mut by_time = HeaderMap::new();
    let newest =
        HeaderValue::from_str(first.header("last-modified")).unwrap_or_else(|e| panic!("{e}"));
    by_time.insert(IF_MODIFIED_SINCE, newest);
    let polled = bob
        .call_headers(Method::GET, "notifications", by_time)
        .await;
    let mut by_tag = HeaderMap::new();
    let tag = HeaderValue::from_str(first.header("etag")).unwrap_or_else(|e| panic!("{e}"));
    by_tag.insert(IF_NONE_MATCH, tag);
    let tagged = bob.call_headers(Method::GET, "notifications", by_tag).await;

    // Then the time answers the list, as live GitHub does, and only the ETag answers 304
    assert_eq!(polled.status.as_u16(), 200, "{:?}", polled.body);
    assert_eq!(tagged.status.as_u16(), 304, "{:?}", tagged.body);
}

#[tokio::test]
async fn a_poll_by_etag_sees_an_older_thread_marked_unread() {
    // Given carol's read thread and, ten minutes later, her unread one
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    open_issue(&alice, "acme/public", "Older", "@carol").await;
    let between = json!(server.clock.now().plus_seconds(300));
    assert_eq!(status(&carol, Method::PUT, "notifications").await, 205);
    server.clock.advance(600);
    open_issue(&alice, "acme/public", "Newer", "@carol").await;
    let first = carol.get("notifications").await;
    assert_eq!(
        titles(&ok(&first, "first").as_array().cloned().unwrap_or_default()),
        ["Newer"]
    );

    // When she marks the older thread unread
    let marked = carol
        .call_json(
            Method::PUT,
            "notifications",
            &json!({"read": false, "last_read_at": between}),
        )
        .await;
    assert_eq!(marked.status.as_u16(), 205, "{:?}", marked.body);

    // Then a poll with the earlier time or the earlier ETag answers both threads
    for (name, value) in [
        (IF_MODIFIED_SINCE, first.header("last-modified")),
        (IF_NONE_MATCH, first.header("etag")),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(
            name.clone(),
            HeaderValue::from_str(value).unwrap_or_else(|e| panic!("{e}")),
        );
        let polled = carol
            .call_headers(Method::GET, "notifications", headers)
            .await;
        assert_eq!(polled.status.as_u16(), 200, "{name}");
        let threads = ok(&polled, "polled")
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(titles(&threads), ["Newer", "Older"], "{name}");
    }
}

#[tokio::test]
async fn a_seeded_thread_takes_its_subject_reason_and_times_from_the_seed() {
    // Given a release thread and a pull request thread that the admin API makes for bob
    let server = start_with(vec![json!({"kind": "pull_request",
        "repository": "acme/public", "user": "alice", "title": "Add the feature",
        "head": "feature", "base": "main"})])
    .await;
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let release = "https://api.github.com/repos/acme/public/releases/1";
    seed_thread(
        &server,
        &json!({"user": "bob", "repository": "acme/public", "reason": "security_alert",
                "subject": {"type": "Release", "title": "v2.0.0", "url": release,
                            "latest_comment_url": release},
                "unread": false, "updated_at": "2025-12-01T00:00:00Z",
                "last_read_at": "2025-12-02T00:00:00Z"}),
    )
    .await;
    seed_thread(
        &server,
        &json!({"user": "bob", "repository": "acme/public", "number": 1,
                "reason": "review_requested"}),
    )
    .await;

    // When bob lists all his notifications
    let threads = list(&bob, "notifications?all=true").await;

    // Then both threads are as given, the newer first
    assert_eq!(titles(&threads), ["Add the feature", "v2.0.0"]);
    assert_eq!(threads[0]["reason"], "review_requested");
    assert_eq!(threads[0]["unread"], true);
    assert_eq!(threads[0]["subject"]["type"], "PullRequest");
    assert_eq!(
        threads[0]["subject"]["url"],
        format!("{}/repos/acme/public/pulls/1", server.base)
    );
    assert_eq!(threads[1]["reason"], "security_alert");
    assert_eq!(threads[1]["unread"], false);
    assert_eq!(threads[1]["updated_at"], "2025-12-01T00:00:00Z");
    assert_eq!(threads[1]["last_read_at"], "2025-12-02T00:00:00Z");
    assert_eq!(
        threads[1]["subject"],
        json!({"title": "v2.0.0", "url": release, "latest_comment_url": release,
               "type": "Release"})
    );

    // And a thread with a reason of its own has a subscription with that reason
    let subscription = ok(
        &bob.get(&format!("{}/subscription", thread_path(&threads[0])))
            .await,
        "subscription",
    );
    assert_eq!(subscription["reason"], "review_requested");

    // And a second object for the same pull request sets the reason of that subscription
    seed_thread(
        &server,
        &json!({"user": "bob", "repository": "acme/public", "number": 1, "reason": "assign"}),
    )
    .await;
    let subscription = ok(
        &bob.get(&format!("{}/subscription", thread_path(&threads[0])))
            .await,
        "subscription",
    );
    assert_eq!(subscription["reason"], "assign");

    // And a later comment on the pull request moves the seeded thread
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    server.clock.advance(60);
    comment(&alice, "acme/public", 1, "Ready").await;
    let moved = list(&bob, "notifications").await;
    assert_eq!(moved[0]["id"], threads[0]["id"]);
    assert_eq!(moved[0]["updated_at"], json!(server.clock.now()));
}

#[tokio::test]
async fn a_seeded_thread_needs_a_user_a_repository_a_known_reason_and_one_subject() {
    // Given a running server
    let server = start().await;
    let subject = release("v1");

    // When a thread names an unknown user, an org, an unknown repository, an unknown reason,
    // an unknown issue, both subjects, none, or a subject without a link
    for thread in [
        json!({"user": "bob", "repository": "acme/public",
               "subject": {"type": "Release", "title": "v1"}}),
        json!({"user": "nobody", "repository": "acme/public", "subject": subject}),
        json!({"user": "acme", "repository": "acme/public", "subject": subject}),
        json!({"user": "bob", "repository": "acme/nope", "subject": subject}),
        json!({"user": "bob", "repository": "acme/public", "subject": subject,
               "reason": "boredom"}),
        json!({"user": "bob", "repository": "acme/public", "number": 99}),
        json!({"user": "bob", "repository": "acme/public", "number": 1, "subject": subject}),
        json!({"user": "bob", "repository": "acme/public"}),
        json!({"user": "bob", "repository": "acme/public", "subject": subject,
               "updated_at": "2026-02-30T00:00:00Z"}),
        json!({"user": "bob", "repository": "acme/public", "subject": subject,
               "updated_at": "2099-01-01T00:00:00Z"}),
    ] {
        let refused = server
            .admin(Method::POST, "notification", Some(&thread))
            .await;

        // Then the admin API refuses it
        assert_eq!(refused.status.as_u16(), 422, "{thread}");
    }
}

#[tokio::test]
async fn a_thread_is_found_only_by_its_user() {
    // Given bob's thread
    let server = start().await;
    seed_thread(
        &server,
        &json!({"user": "bob", "repository": "acme/public", "reason": "manual",
                "subject": release("v1")}),
    )
    .await;
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let thread = thread_path(&list(&bob, "notifications").await[0]);
    let subscription = format!("{thread}/subscription");
    let plus = thread.replace("threads/", "threads/+");
    let padded = thread.replace("threads/", "threads/0");
    let minus = thread.replace("threads/", "threads/-");

    // When alice uses its ID, and bob an ID that is no thread or no number
    for path in [
        thread.as_str(),
        "notifications/threads/1",
        "notifications/threads/abc",
        minus.as_str(),
        "notifications/threads/99999999999999999999",
    ] {
        let client = if path == thread { &alice } else { &bob };
        for method in [Method::GET, Method::PATCH, Method::DELETE] {
            // Then the thread is not found
            assert_eq!(
                status(client, method.clone(), path).await,
                404,
                "{method} {path}"
            );
        }
    }
    for method in [Method::GET, Method::PUT, Method::DELETE] {
        assert_eq!(
            status(&alice, method.clone(), &subscription).await,
            404,
            "{method}"
        );
    }
    assert_eq!(status(&bob, Method::GET, &subscription).await, 200);

    // And bob finds it by its ID with a plus sign or a leading zero, as live GitHub does
    for path in [plus.as_str(), padded.as_str()] {
        assert_eq!(status(&bob, Method::GET, path).await, 200, "{path}");
    }
}

#[tokio::test]
async fn notifications_need_a_user_token_with_the_notifications_or_repo_scope() {
    // Given carol's threads in the public and the private repository
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    open_issue(&alice, "acme/public", "In public", "@carol").await;
    open_issue(&alice, "acme/private", "In private", "@carol").await;
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    assert_eq!(list(&carol, "notifications").await.len(), 2);

    // When she reads them with a token that has only the notifications scope
    let scoped = as_user(&server, CAROL_NOTIFICATIONS_TOKEN);
    let threads = list(&scoped, "notifications").await;

    // Then she gets the thread of the repository that this token can see
    assert_eq!(titles(&threads), ["In public"]);

    // And a token without a scope, an App's user token, an installation token and an
    // anonymous caller get none
    for path in ["notifications", "repos/acme/public/notifications"] {
        let scopeless = as_user(&server, ALICE_SCOPELESS_TOKEN).get(path).await;
        assert_eq!(scopeless.status.as_u16(), 403, "{path}");
        assert_eq!(
            scopeless.header("x-accepted-oauth-scopes"),
            "notifications, repo"
        );
        for token in [ALICE_APP_TOKEN, INSTALLATION_TOKEN] {
            let refused = as_user(&server, token).get(path).await;
            assert_eq!(refused.status.as_u16(), 403, "{path} {token}");
        }
        let anonymous = GoGithub::new(&server).get(path).await;
        assert_eq!(anonymous.status.as_u16(), 401, "{path}");
    }

    // And every other notification route refuses the same three tokens
    let thread = thread_path(&threads[0]);
    let subscription = format!("{thread}/subscription");
    for (method, path) in [
        (Method::PUT, "notifications"),
        (Method::PUT, "repos/acme/public/notifications"),
        (Method::GET, thread.as_str()),
        (Method::PATCH, thread.as_str()),
        (Method::DELETE, thread.as_str()),
        (Method::GET, subscription.as_str()),
        (Method::PUT, subscription.as_str()),
        (Method::DELETE, subscription.as_str()),
    ] {
        for token in [ALICE_SCOPELESS_TOKEN, ALICE_APP_TOKEN, INSTALLATION_TOKEN] {
            let refused = status(&as_user(&server, token), method.clone(), path).await;
            assert_eq!(refused, 403, "{method} {path} {token}");
        }
    }

    // And a private repository is not found by a token without a scope, as an absent one
    let scopeless = as_user(&server, ALICE_SCOPELESS_TOKEN);
    for repository in ["acme/private", "acme/absent"] {
        let path = format!("repos/{repository}/notifications");
        for method in [Method::GET, Method::PUT] {
            assert_eq!(
                status(&scopeless, method.clone(), &path).await,
                404,
                "{method} {path}"
            );
        }
    }
}

#[tokio::test]
async fn deleting_a_repository_removes_its_threads() {
    // Given bob's threads in a repository of his own and in the public repository
    let server = start().await;
    let created = server
        .admin(
            Method::POST,
            "repository",
            Some(&json!({"owner": "acme", "name": "doomed", "visibility": "public"})),
        )
        .await;
    assert!(created.status.is_success(), "{:?}", created.body);
    for (repository, title) in [("acme/doomed", "Doomed"), ("acme/public", "Kept")] {
        seed_thread(
            &server,
            &json!({"user": "bob", "repository": repository,
                    "subject": release(title)}),
        )
        .await;
    }
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let threads = list(&bob, "notifications").await;
    let doomed = threads
        .iter()
        .find(|t| t["subject"]["title"] == "Doomed")
        .map_or_default(thread_path);

    // When the first repository is deleted
    let deleted = server
        .admin(Method::DELETE, "repos/acme/doomed", None)
        .await;
    assert_eq!(deleted.status.as_u16(), 204, "{:?}", deleted.body);

    // Then its thread is gone and the other is left
    assert_eq!(status(&bob, Method::GET, &doomed).await, 404);
    assert_eq!(
        titles(&list(&bob, "notifications?all=true").await),
        ["Kept"]
    );
}

#[tokio::test]
async fn an_archived_repository_still_lists_and_marks_its_notifications() {
    // Given bob's unread thread in an archived repository
    let server = start_with(vec![
        json!({"kind": "repository", "owner": "acme", "name": "old", "visibility": "public",
               "archived": true}),
        json!({"kind": "notification", "user": "bob", "repository": "acme/old",
               "subject": release("Last words")}),
    ])
    .await;
    let bob = as_user(&server, fixture::BOB_TOKEN);

    // When bob lists its notifications and marks them as read
    let path = "repos/acme/old/notifications";
    let listed = list(&bob, path).await;
    let marked = bob.call(Method::PUT, path).await;

    // Then both pass, as neither changes the repository
    assert_eq!(titles(&listed), ["Last words"]);
    assert_eq!(marked.status.as_u16(), 205, "{:?}", marked.body);
    assert_eq!(list(&bob, path).await, NOTHING);
}

#[tokio::test]
async fn a_page_names_the_time_of_its_own_first_thread() {
    // Given bob with an older and a newer thread
    let server = start_with(vec![
        json!({"kind": "notification", "user": "bob", "repository": "acme/public",
               "subject": release("older"), "updated_at": "2025-12-01T00:00:00Z"}),
        json!({"kind": "notification", "user": "bob", "repository": "acme/public",
               "subject": release("newer"), "updated_at": "2025-12-02T00:00:00Z"}),
    ])
    .await;
    let bob = as_user(&server, fixture::BOB_TOKEN);

    // When bob reads each page of one thread
    let first = bob.get("notifications?per_page=1").await;
    let second = bob.get("notifications?per_page=1&page=2").await;

    // Then each page sends the update time of its own thread
    assert_eq!(
        first.header("last-modified"),
        "Tue, 02 Dec 2025 00:00:00 GMT"
    );
    assert_eq!(
        second.header("last-modified"),
        "Mon, 01 Dec 2025 00:00:00 GMT"
    );
    assert_eq!(
        titles(
            &ok(&second, "second")
                .as_array()
                .cloned()
                .unwrap_or_default()
        ),
        ["older"]
    );
}

#[tokio::test]
async fn a_mention_is_read_from_the_issue_as_it_was_opened() {
    // Given alice's issue, opened without a mention in a repository that bob can write to
    let server = start_with(vec![json!({"kind": "repository", "owner": "acme",
        "name": "tools", "visibility": "public",
        "collaborators": [{"login": "bob", "permission": "write"}]})])
    .await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    watch(&carol, "acme/tools").await;
    let number = open_issue(&alice, "acme/tools", "Fix the build", "No one named").await;

    // When alice edits the title and the body, to mention bob, before anyone reads
    // notifications
    ok(
        &alice
            .call_json(
                Method::PATCH,
                &format!("repos/acme/tools/issues/{number}"),
                &json!({"title": "Fix it all", "body": "cc @bob"}),
            )
            .await,
        "edit",
    );

    // Then bob has no notification, as hubdouble makes none for the edit of a body
    assert_eq!(list(&bob, "notifications?all=true").await, NOTHING);

    // And carol's thread has the title that the issue was opened with
    assert_eq!(
        titles(&list(&carol, "notifications").await),
        ["Fix the build"]
    );
}

#[tokio::test]
async fn an_own_close_keeps_the_title_of_the_notification_before_it() {
    // Given alice's notification for bob's comment on her issue
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let number = open_issue(&alice, "acme/public", "Old", "").await;
    comment(&bob, "acme/public", number, "Same here").await;
    assert_eq!(titles(&list(&alice, "notifications").await), ["Old"]);

    // When alice renames the issue and closes it
    ok(
        &alice
            .call_json(
                Method::PATCH,
                &format!("repos/acme/public/issues/{number}"),
                &json!({"title": "New", "state": "closed"}),
            )
            .await,
        "rename and close",
    );

    // Then her notification keeps the title of the event that notified her
    assert_eq!(titles(&list(&alice, "notifications").await), ["Old"]);
}

#[tokio::test]
async fn a_notification_leaves_after_three_months_and_comes_back_with_a_new_event() {
    // Given bob's read thread for alice's issue
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    watch(&bob, "acme/public").await;
    let number = open_issue(&alice, "acme/public", "Fix the build", "").await;
    let thread = thread_path(&list(&bob, "notifications").await[0]);
    assert_eq!(status(&bob, Method::PATCH, &thread).await, 205);

    // When 90 days pass
    server.clock.advance(90 * 24 * 60 * 60);

    // Then the thread is still listed, and a second later it is gone
    assert_eq!(list(&bob, "notifications?all=true").await.len(), 1);
    server.clock.advance(1);
    assert_eq!(list(&bob, "notifications?all=true").await, NOTHING);
    assert_eq!(status(&bob, Method::GET, &thread).await, 404);

    // When alice comments
    comment(&alice, "acme/public", number, "Still broken").await;

    // Then the same thread is back
    let back = list(&bob, "notifications").await;
    assert_eq!(thread_path(&back[0]), thread);
}

#[tokio::test]
async fn an_assignment_notifies_the_user_who_was_assigned_then_though_not_now() {
    // Given alice's issue in a repository that bob can write to, with no notification read yet
    let server = start_with(vec![json!({"kind": "repository", "owner": "acme",
        "name": "tools", "visibility": "public",
        "collaborators": [{"login": "bob", "permission": "write"}]})])
    .await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let number = open_issue(&alice, "acme/tools", "Fix the build", "").await;
    let issue = format!("repos/acme/tools/issues/{number}");

    // When alice assigns bob and takes the assignment back before bob reads notifications
    for assignees in [json!(["bob"]), json!([])] {
        ok(
            &alice
                .call_json(Method::PATCH, &issue, &json!({"assignees": assignees}))
                .await,
            "assign",
        );
    }

    // Then bob has the notification of the assignment
    let his = list(&bob, "notifications").await;
    assert_eq!(his[0]["reason"], "assign");
    assert_eq!(titles(&his), ["Fix the build"]);
}

#[tokio::test]
async fn an_assignment_takes_priority_over_an_earlier_comment_and_a_later_mention() {
    // Given bob, who follows alice's issue because he commented on it
    let server = start_with(vec![json!({"kind": "repository", "owner": "acme",
        "name": "tools", "visibility": "public",
        "collaborators": [{"login": "bob", "permission": "write"}]})])
    .await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let number = open_issue(&alice, "acme/tools", "Fix the build", "").await;
    comment(&bob, "acme/tools", number, "Same here").await;

    // When alice assigns him and then mentions him
    ok(
        &alice
            .call_json(
                Method::PATCH,
                &format!("repos/acme/tools/issues/{number}"),
                &json!({"assignees": ["bob"]}),
            )
            .await,
        "assign",
    );
    comment(&alice, "acme/tools", number, "@bob please look").await;

    // Then his thread and its subscription have the reason assign
    let his = list(&bob, "notifications").await;
    assert_eq!(his[0]["reason"], "assign");
    let subscription = ok(
        &bob.get(&format!("{}/subscription", thread_path(&his[0])))
            .await,
        "subscription",
    );
    assert_eq!(subscription["reason"], "assign");
}

#[tokio::test]
async fn an_event_older_than_thirty_days_makes_no_thread() {
    // Given bob, who watches the repository, and alice's issue that no notification request
    // has read
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    watch(&bob, "acme/public").await;
    open_issue(&alice, "acme/public", "Long ago", "").await;

    // When 30 days and a second pass before bob reads his notifications
    server.clock.advance(30 * 24 * 60 * 60 + 1);

    // Then the issue notifies nobody, as the activity log keeps an event for 30 days
    assert_eq!(list(&bob, "notifications?all=true").await, NOTHING);

    // And a new issue notifies him
    open_issue(&alice, "acme/public", "Today", "").await;
    assert_eq!(titles(&list(&bob, "notifications").await), ["Today"]);
}

#[tokio::test]
async fn a_request_that_answers_not_found_still_keeps_the_threads_it_made() {
    // Given bob, who watches the repository and has read the thread of alice's issue
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    watch(&bob, "acme/public").await;
    let number = open_issue(&alice, "acme/public", "Fix the build", "").await;
    let thread = thread_path(&list(&bob, "notifications").await[0]);
    assert_eq!(status(&bob, Method::PATCH, &thread).await, 205);

    // When alice comments, and bob's next request reads the subscription that a watcher
    // does not have
    comment(&alice, "acme/public", number, "Any news?").await;
    let absent = bob.get(&format!("{thread}/subscription")).await;
    assert_eq!(absent.status.as_u16(), 404, "{:?}", absent.body);
    assert_eq!(absent.json()["status"], "404");
    assert_eq!(
        absent.header("x-accepted-oauth-scopes"),
        "notifications, repo"
    );

    // Then the comment is not lost when its event has left the activity log
    server.clock.advance(31 * 24 * 60 * 60);
    assert_eq!(
        titles(&list(&bob, "notifications").await),
        ["Fix the build"]
    );
}

#[tokio::test]
async fn an_event_of_a_private_repository_stays_private_after_the_repository_is_public() {
    // Given alice's issue in the private repository that mentions dave, who has no role there
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let dave = as_user(&server, DAVE_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    open_issue(
        &alice,
        "acme/private",
        "Internal incident",
        "@dave and @carol",
    )
    .await;

    // When the repository becomes public before anyone reads notifications
    let public = server
        .admin(
            Method::PATCH,
            "repos/acme/private",
            Some(&json!({"visibility": "public"})),
        )
        .await;
    assert!(public.status.is_success(), "{:?}", public.body);

    // Then dave gets no thread for the event, and carol, a collaborator, gets hers
    assert_eq!(list(&dave, "notifications?all=true").await, NOTHING);
    assert_eq!(
        titles(&list(&carol, "notifications").await),
        ["Internal incident"]
    );
}

#[tokio::test]
async fn a_review_notifies_the_author_and_a_bare_approval_keeps_an_ignored_thread_quiet() {
    // Given alice's seeded pull request in a repository that bob can write to
    let server = start_with(vec![
        json!({"kind": "repository", "owner": "acme", "name": "tools", "visibility": "public",
               "files": {"README.md": "# tools\n"},
               "commits": [{"branch": "feature", "message": "add the feature",
                            "files": {"src/feature.txt": "feature\n"}}],
               "collaborators": [{"login": "bob", "permission": "write"}]}),
        json!({"kind": "pull_request", "repository": "acme/tools", "user": "alice",
               "title": "Add the feature", "head": "feature", "base": "main"}),
    ])
    .await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    let reviews = "repos/acme/tools/pulls/1/reviews";

    // When bob submits a review with a body that mentions carol and with a comment on a line
    let review = ok(
        &bob.post(
            reviews,
            &json!({"event": "COMMENT", "body": "cc @carol",
                    "comments": [{"path": "src/feature.txt", "line": 1, "body": "A nit"}]}),
        )
        .await,
        "review",
    );
    assert_eq!(review["state"], "COMMENTED");

    // Then alice is notified as the author, with the review comment as the latest, and carol
    // for the mention
    let hers = list(&alice, "notifications").await;
    assert_eq!(hers[0]["reason"], "author");
    assert_eq!(hers[0]["subject"]["type"], "PullRequest");
    let latest = hers[0]["subject"]["latest_comment_url"]
        .as_str()
        .unwrap_or_default();
    assert!(
        latest.contains("/repos/acme/tools/pulls/comments/"),
        "{latest}"
    );
    assert_eq!(list(&carol, "notifications").await[0]["reason"], "mention");

    // When bob ignores his thread, approves without a body, and alice comments
    comment(&alice, "acme/tools", 1, "Thanks").await;
    let his = list(&bob, "notifications").await;
    assert_eq!(his[0]["reason"], "comment");
    let thread = thread_path(&his[0]);
    ok(
        &bob.call_json(
            Method::PUT,
            &format!("{thread}/subscription"),
            &json!({"ignored": true}),
        )
        .await,
        "ignore",
    );
    assert_eq!(status(&bob, Method::PATCH, &thread).await, 205);
    ok(
        &bob.post(reviews, &json!({"event": "APPROVE"})).await,
        "approve",
    );
    comment(&alice, "acme/tools", 1, "Merging soon").await;

    // Then the bare approval was no comment, so the thread stays ignored
    assert_eq!(list(&bob, "notifications").await, NOTHING);
}

#[tokio::test]
async fn an_oauth_app_token_needs_the_same_scopes_as_a_personal_token() {
    // Given carol's unread threads in the public and the private repository
    let server = start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    open_issue(&alice, "acme/public", "In public", "@carol").await;
    open_issue(&alice, "acme/private", "In private", "@carol").await;
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    let thread = thread_path(&list(&carol, "notifications").await[0]);

    // When an OAuth App token of hers without a scope uses the notification routes
    let scopeless = as_user(&server, CAROL_OAUTH_SCOPELESS_TOKEN);
    for (method, path) in [
        (Method::GET, "notifications"),
        (Method::PUT, "notifications"),
        (Method::GET, "repos/acme/public/notifications"),
        (Method::PUT, "repos/acme/public/notifications"),
        (Method::GET, thread.as_str()),
        (Method::PATCH, thread.as_str()),
    ] {
        let refused = scopeless.call(method.clone(), path).await;

        // Then each refuses it and names the scopes, and nothing is marked
        assert_eq!(refused.status.as_u16(), 403, "{method} {path}");
        assert_eq!(
            refused.header("x-accepted-oauth-scopes"),
            "notifications, repo",
            "{method} {path}"
        );
    }
    assert_eq!(list(&carol, "notifications").await.len(), 2);

    // When an OAuth App token with only the notifications scope lists and marks all
    let scoped = as_user(&server, CAROL_OAUTH_NOTIFICATIONS_TOKEN);
    let listed = list(&scoped, "notifications").await;
    assert_eq!(status(&scoped, Method::PUT, "notifications").await, 205);
    let hidden = status(&scoped, Method::GET, "repos/acme/private/notifications").await;

    // Then it reaches only the public repository, as a personal token with that scope
    assert_eq!(titles(&listed), ["In public"]);
    assert_eq!(hidden, 404);
    assert_eq!(titles(&list(&carol, "notifications").await), ["In private"]);
}
