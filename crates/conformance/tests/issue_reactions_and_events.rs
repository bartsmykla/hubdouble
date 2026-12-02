use std::collections::BTreeMap;

use http::header::IF_MODIFIED_SINCE;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use hubdouble_api_issues::PinnedComments;
use hubdouble_model::{Access, Clock, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::fixture::{
    ALICE, ALICE_ID, ALICE_TOKEN, APP_ID, BOB_TOKEN, INSTALLATION_ID, WEBHOOK_SECRET,
};
use hubdouble_testkit::validate::webhook_payload;
use hubdouble_testkit::{Answer, Delivery, GoGithub, TestServer};
use serde_json::{Value, json};

const METADATA_TOKEN: &str = "ghs_metadataonly0000000000000000000000";
const REPO: &str = "repos/acme/public";

async fn start() -> TestServer {
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "pull_request", "repository": "acme/public", "user": ALICE,
                      "title": "Ship the feature", "head": "feature", "base": "main"}),
        )
        .start()
        .await;
    let now = server.clock.now();
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: METADATA_TOKEN.to_owned(),
                kind: TokenKind::Installation,
                app_id: Some(APP_ID),
                installation_id: Some(INSTALLATION_ID),
                user_id: None,
                repo_ids: None,
                permissions: BTreeMap::from([("metadata".to_owned(), Access::Read)]),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: now,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("add the metadata token: {e:?}"));
    server
}

fn client(server: &TestServer, token: &str) -> GoGithub {
    GoGithub::new(server).with_token(token)
}

async fn made(gh: &GoGithub, path: &str, body: &Value) -> Value {
    let answer = gh.post(path, body).await;
    assert_eq!(
        answer.status,
        StatusCode::CREATED,
        "{path}: {}",
        answer.json()
    );
    answer.json()
}

async fn read(gh: &GoGithub, path: &str) -> Value {
    let answer = gh.get(path).await;
    assert_eq!(answer.status, StatusCode::OK, "{path}: {}", answer.json());
    answer.json()
}

async fn delete(gh: &GoGithub, path: &str) -> Answer {
    gh.call(Method::DELETE, path).await
}

async fn put(gh: &GoGithub, path: &str) -> Answer {
    gh.call(Method::PUT, path).await
}

async fn issue_with_comments(gh: &GoGithub, comments: usize) -> (i64, Vec<i64>) {
    let issue = made(gh, &format!("{REPO}/issues"), &json!({"title": "t"})).await;
    let number = number_of(&issue["number"]);
    let mut ids = Vec::new();
    for n in 0..comments {
        let path = format!("{REPO}/issues/{number}/comments");
        let comment = made(gh, &path, &json!({"body": format!("comment {n}")})).await;
        ids.push(number_of(&comment["id"]));
    }
    (number, ids)
}

fn number_of(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("not a number: {v}"))
}

fn ids(list: &Value) -> Vec<i64> {
    list.as_array()
        .unwrap_or_else(|| panic!("not a list: {list}"))
        .iter()
        .map(|item| number_of(&item["id"]))
        .collect()
}

fn ends_with(url: &Value, path: &str) -> bool {
    url.as_str()
        .is_some_and(|u| u.ends_with(&format!("/{}", path.trim_start_matches('/'))))
}

fn counts(subject: &Value) -> (Value, Value, Value) {
    let r = &subject["reactions"];
    (
        r["total_count"].clone(),
        r["+1"].clone(),
        r["heart"].clone(),
    )
}

fn sent(all: &[Delivery], action: &str) -> Vec<Value> {
    all.iter()
        .filter(|d| {
            d.header("x-github-hook-installation-target-id") == APP_ID.to_string()
                && d.header("x-github-event") == "issue_comment"
        })
        .map(|d| (d, d.json()))
        .filter(|(_, p)| p["action"] == json!(action))
        .map(|(d, p)| {
            if let Err(errors) = webhook_payload("issue_comment", Some(action), &p) {
                panic!("issue_comment.{action} breaks octokit's schema: {errors:?}");
            }
            assert!(d.signed_with(WEBHOOK_SECRET));
            p
        })
        .collect()
}

#[tokio::test]
async fn an_issue_takes_reactions_that_its_rollup_counts_and_a_repeat_answers_the_same_reaction() {
    // Given an issue of acme/public
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let bob = client(&server, BOB_TOKEN);
    let (number, _) = issue_with_comments(&alice, 0).await;
    let path = format!("{REPO}/issues/{number}/reactions");

    // When two users react, one of them twice with the same content, and one with no known content
    let heart = alice.post(&path, &json!({"content": "heart"})).await;
    let again = alice.post(&path, &json!({"content": "heart"})).await;
    let plus = bob.post(&path, &json!({"content": "+1"})).await;
    let unknown = alice.post(&path, &json!({"content": "thumbs"})).await;
    let missing = alice.post(&path, &json!({})).await;

    // Then a new reaction answers 201, the repeat 200 with the same reaction, and a wrong content 422
    assert_eq!(heart.status, StatusCode::CREATED);
    assert_eq!(heart.json()["content"], json!("heart"));
    assert_eq!(heart.json()["user"]["login"], json!(ALICE));
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(again.json()["id"], heart.json()["id"]);
    assert_eq!(plus.status, StatusCode::CREATED);
    assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(missing.status, StatusCode::UNPROCESSABLE_ENTITY);
    let all = read(&alice, &path).await;
    assert_eq!(
        ids(&all),
        [
            heart.json()["id"].as_i64().unwrap(),
            plus.json()["id"].as_i64().unwrap()
        ]
    );
    let hearts = read(&alice, &format!("{path}?content=heart")).await;
    assert_eq!(ids(&hearts), [heart.json()["id"].as_i64().unwrap()]);
    let second = alice.get(&format!("{path}?per_page=1&page=2")).await;
    assert_eq!(ids(&second.json()), [plus.json()["id"].as_i64().unwrap()]);
    assert!(second.header("link").contains(r#"rel="prev""#));
    assert!(!second.header("link").contains(r#"rel="next""#));
    let issue = read(&alice, &format!("{REPO}/issues/{number}")).await;
    assert_eq!(counts(&issue), (json!(2), json!(1), json!(1)));
    assert!(ends_with(&issue["reactions"]["url"], &path));
}

#[tokio::test]
async fn a_reaction_is_deleted_by_its_author_through_its_own_subject_and_leaves_the_rollups() {
    // Given a reaction of alice and of bob on an issue and on its comment
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let bob = client(&server, BOB_TOKEN);
    let (number, comments) = issue_with_comments(&alice, 1).await;
    let (other, _) = issue_with_comments(&alice, 0).await;
    let on_issue = format!("{REPO}/issues/{number}/reactions");
    let on_comment = format!("{REPO}/issues/comments/{}/reactions", comments[0]);
    let issue_heart = made(&alice, &on_issue, &json!({"content": "heart"})).await["id"].clone();
    let issue_plus = made(&bob, &on_issue, &json!({"content": "+1"})).await["id"].clone();
    let comment_heart = made(&alice, &on_comment, &json!({"content": "heart"})).await["id"].clone();
    made(&bob, &on_comment, &json!({"content": "+1"})).await;

    // When bob deletes alice's reaction, alice deletes hers through another subject, then her own
    let by_other = delete(&bob, &format!("{on_issue}/{issue_heart}")).await;
    let wrong_issue = delete(
        &alice,
        &format!("{REPO}/issues/{other}/reactions/{issue_heart}"),
    )
    .await;
    let comment_as_issue = delete(&alice, &format!("{on_issue}/{comment_heart}")).await;
    let issue_as_comment = delete(&alice, &format!("{on_comment}/{issue_heart}")).await;
    let removed = delete(&alice, &format!("{on_issue}/{issue_heart}")).await;
    let removed_comment = delete(&alice, &format!("{on_comment}/{comment_heart}")).await;
    let again = delete(&alice, &format!("{on_issue}/{issue_heart}")).await;

    // Then only the author's delete through the reaction's own subject removes it
    assert_eq!(by_other.status, StatusCode::FORBIDDEN);
    assert_eq!(wrong_issue.status, StatusCode::NOT_FOUND);
    assert_eq!(comment_as_issue.status, StatusCode::NOT_FOUND);
    assert_eq!(issue_as_comment.status, StatusCode::NOT_FOUND);
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    assert_eq!(removed_comment.status, StatusCode::NO_CONTENT);
    assert_eq!(again.status, StatusCode::NOT_FOUND);
    assert_eq!(
        ids(&read(&alice, &on_issue).await),
        [issue_plus.as_i64().unwrap()]
    );
    let issue = read(&alice, &format!("{REPO}/issues/{number}")).await;
    assert_eq!(counts(&issue), (json!(1), json!(1), json!(0)));
    let comment = read(&alice, &format!("{REPO}/issues/comments/{}", comments[0])).await;
    assert_eq!(counts(&comment), (json!(1), json!(1), json!(0)));
}

#[tokio::test]
async fn a_locked_conversation_takes_no_reaction_from_anyone() {
    // Given a reaction of a writer on an issue and on its comment
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let (number, comments) = issue_with_comments(&alice, 1).await;
    let on_issue = format!("{REPO}/issues/{number}/reactions");
    let on_comment = format!("{REPO}/issues/comments/{}/reactions", comments[0]);
    let issue_heart = made(&alice, &on_issue, &json!({"content": "heart"})).await["id"].clone();
    let comment_heart = made(&alice, &on_comment, &json!({"content": "heart"})).await["id"].clone();

    // When the writer locks the issue, reacts, removes a reaction, and reacts after the unlock
    let lock = format!("{REPO}/issues/{number}/lock");
    assert_eq!(put(&alice, &lock).await.status, StatusCode::NO_CONTENT);
    let on_locked = alice.post(&on_issue, &json!({"content": "+1"})).await;
    let on_locked_comment = alice.post(&on_comment, &json!({"content": "+1"})).await;
    let removed = delete(&alice, &format!("{on_issue}/{issue_heart}")).await;
    let removed_comment = delete(&alice, &format!("{on_comment}/{comment_heart}")).await;
    assert_eq!(delete(&alice, &lock).await.status, StatusCode::NO_CONTENT);
    let unlocked = alice.post(&on_issue, &json!({"content": "+1"})).await;

    // Then every reaction write of the locked conversation is refused and changes nothing
    assert_eq!(on_locked.status, StatusCode::FORBIDDEN);
    assert_eq!(on_locked_comment.status, StatusCode::FORBIDDEN);
    assert_eq!(removed.status, StatusCode::FORBIDDEN);
    assert_eq!(removed_comment.status, StatusCode::FORBIDDEN);
    assert_eq!(
        ids(&read(&alice, &on_comment).await),
        [number_of(&comment_heart)]
    );
    assert_eq!(unlocked.status, StatusCode::CREATED);
    let issue = read(&alice, &format!("{REPO}/issues/{number}")).await;
    assert_eq!(counts(&issue), (json!(2), json!(1), json!(1)));
}

#[tokio::test]
async fn every_route_hides_an_unseen_repository_and_needs_an_issues_grant() {
    // Given an issue with a comment, a pin and a reaction on each
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let (number, comments) = issue_with_comments(&alice, 1).await;
    let comment = comments[0];
    let reaction = made(
        &alice,
        &format!("{REPO}/issues/{number}/reactions"),
        &json!({"content": "eyes"}),
    )
    .await["id"]
        .clone();
    let comment_reaction = made(
        &alice,
        &format!("{REPO}/issues/comments/{comment}/reactions"),
        &json!({"content": "eyes"}),
    )
    .await["id"]
        .clone();
    let pinned = put(&alice, &format!("{REPO}/issues/comments/{comment}/pin")).await;
    assert_eq!(pinned.status, StatusCode::OK);
    let labeled = alice
        .post(
            &format!("{REPO}/issues/{number}/labels"),
            &json!({"labels": ["bug"]}),
        )
        .await;
    assert_eq!(labeled.status, StatusCode::OK);
    let event = read(&alice, &format!("{REPO}/issues/events")).await;
    let event_id = number_of(&event[0]["id"]);
    let bob = client(&server, BOB_TOKEN);
    let metadata_only = client(&server, METADATA_TOKEN);
    let calls: Vec<(Method, String)> = vec![
        (Method::GET, format!("issues/{number}/reactions")),
        (Method::POST, format!("issues/{number}/reactions")),
        (
            Method::DELETE,
            format!("issues/{number}/reactions/{reaction}"),
        ),
        (
            Method::DELETE,
            format!("issues/comments/{comment}/reactions/{comment_reaction}"),
        ),
        (Method::GET, "issues/events".to_owned()),
        (Method::GET, format!("issues/events/{event_id}")),
        (Method::PUT, format!("issues/comments/{comment}/pin")),
        (Method::DELETE, format!("issues/comments/{comment}/pin")),
    ];
    for (method, path) in calls {
        // When
        let hidden = bob
            .call_json(
                method.clone(),
                &format!("repos/acme/private/{path}"),
                &json!({"content": "eyes"}),
            )
            .await;
        let denied = metadata_only
            .call_json(
                method.clone(),
                &format!("{REPO}/{path}"),
                &json!({"content": "eyes"}),
            )
            .await;

        // Then
        assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{method} {path}");
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert!(
            denied
                .header("x-accepted-github-permissions")
                .contains("issues="),
            "{method} {path}"
        );
    }
}

#[tokio::test]
async fn the_repository_lists_its_issue_events_newest_first_each_with_its_issue() {
    // Given an issue that is labeled and then closed, and a pull request that is merged
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let (number, _) = issue_with_comments(&alice, 0).await;
    server.clock.advance(60);
    let labeled = alice
        .post(
            &format!("{REPO}/issues/{number}/labels"),
            &json!({"labels": ["bug"]}),
        )
        .await;
    assert_eq!(labeled.status, StatusCode::OK);
    server.clock.advance(60);
    let closed = alice
        .call_json(
            Method::PATCH,
            &format!("{REPO}/issues/{number}"),
            &json!({"state": "closed"}),
        )
        .await;
    assert_eq!(closed.status, StatusCode::OK);
    server.clock.advance(60);
    let merged = alice
        .call_json(Method::PUT, &format!("{REPO}/pulls/1/merge"), &json!({}))
        .await;
    assert_eq!(merged.status, StatusCode::OK, "{}", merged.json());

    // When the repository's events, two of them, and an event of no repository issue are read
    let events = read(&alice, &format!("{REPO}/issues/events")).await;
    let all = events.as_array().unwrap();
    let split = all
        .iter()
        .position(|e| e["issue"]["number"] != json!(1))
        .unwrap();
    let at = |name: &str| all.iter().position(|e| e["event"] == json!(name)).unwrap();
    let merge = read(
        &alice,
        &format!("{REPO}/issues/events/{}", all[at("merged")]["id"]),
    )
    .await;
    let one = read(
        &alice,
        &format!("{REPO}/issues/events/{}", all[split]["id"]),
    )
    .await;
    let on_pull = read(&alice, &format!("{REPO}/issues/1/events")).await;
    let on_issue = read(&alice, &format!("{REPO}/issues/{number}/events")).await;
    let unknown = alice.get(&format!("{REPO}/issues/events/999999999")).await;
    let elsewhere = alice
        .get(&format!(
            "repos/acme/private/issues/events/{}",
            all[split]["id"]
        ))
        .await;
    let too_deep = alice
        .get(&format!("{REPO}/issues/events?per_page=100&page=301"))
        .await;
    let deepest = alice
        .get(&format!("{REPO}/issues/events?per_page=100&page=300"))
        .await;
    let second = alice
        .get(&format!("{REPO}/issues/events?per_page=1&page=2"))
        .await;

    // Then the list runs newest first, a merge's closed above its merged as GitHub lists them,
    // each event names its issue, and each read and issue list matches the repository list
    assert_eq!(all[0]["event"], json!("closed"));
    assert_eq!(at("merged"), 1);
    assert!(
        all[split..]
            .iter()
            .all(|e| e["issue"]["number"] == json!(number))
    );
    let names: Vec<&Value> = all[split..].iter().map(|e| &e["event"]).collect();
    assert_eq!(names, [&json!("closed"), &json!("labeled")]);
    assert!(ends_with(
        &all[0]["issue"]["pull_request"]["url"],
        &format!("{REPO}/pulls/1")
    ));
    assert_eq!(all[split]["issue"]["state"], json!("closed"));
    assert!(all[split]["issue"].get("closed_by").is_none());
    assert_eq!(merge, all[at("merged")]);
    assert_eq!(one, all[split]);
    assert!(ends_with(
        &one["url"],
        &format!("/{REPO}/issues/events/{}", one["id"])
    ));
    for (own, part) in [(&on_pull, &all[..split]), (&on_issue, &all[split..])] {
        let mut own: Vec<Value> = own.as_array().unwrap().clone();
        for e in &mut own {
            assert!(e.get("issue").is_none());
            e["issue"] = part[0]["issue"].clone();
        }
        own.reverse();
        assert_eq!(own, part);
    }
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert_eq!(elsewhere.status, StatusCode::NOT_FOUND);
    assert_eq!(too_deep.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(deepest.status, StatusCode::OK);
    assert_eq!(second.json(), json!([all[1]]));
    assert!(second.header("link").contains(r#"rel="prev""#));
    assert!(second.header("link").contains(r#"rel="next""#));
}

#[tokio::test]
async fn events_of_one_second_on_two_issues_list_the_later_event_first() {
    // Given two issues at one clock time
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let (older, _) = issue_with_comments(&alice, 0).await;
    let (newer, _) = issue_with_comments(&alice, 0).await;

    // When the newer issue is labeled first and then the older one, in the same second
    for number in [newer, older] {
        let labeled = alice
            .post(
                &format!("{REPO}/issues/{number}/labels"),
                &json!({"labels": ["bug"]}),
            )
            .await;
        assert_eq!(labeled.status, StatusCode::OK);
    }
    let events = read(&alice, &format!("{REPO}/issues/events")).await;

    // Then the later event, on the older issue, comes first, and the IDs fall down the list
    let numbers: Vec<&Value> = events
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["issue"]["number"])
        .collect();
    assert_eq!(numbers, [&json!(older), &json!(newer)]);
    assert!(number_of(&events[0]["id"]) > number_of(&events[1]["id"]));
}

#[tokio::test]
async fn a_label_after_a_merge_in_the_same_second_lists_above_the_merge() {
    // Given an issue, at the clock time of the merge that comes next
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let (number, _) = issue_with_comments(&alice, 0).await;

    // When the pull request is merged and the issue labeled afterwards, in the same second
    let merged = alice
        .call_json(Method::PUT, &format!("{REPO}/pulls/1/merge"), &json!({}))
        .await;
    assert_eq!(merged.status, StatusCode::OK);
    let labeled = alice
        .post(
            &format!("{REPO}/issues/{number}/labels"),
            &json!({"labels": ["bug"]}),
        )
        .await;
    assert_eq!(labeled.status, StatusCode::OK);
    let events = read(&alice, &format!("{REPO}/issues/events")).await;

    // Then the label is the newest event, and the merge's closed and merged follow it
    let all = events.as_array().unwrap();
    assert_eq!(all[0]["event"], json!("labeled"));
    assert_eq!(all[0]["issue"]["number"], json!(number));
    let pull: Vec<&Value> = all[1..]
        .iter()
        .filter(|e| e["event"] == json!("closed") || e["event"] == json!("merged"))
        .map(|e| &e["event"])
        .collect();
    assert_eq!(pull, [&json!("closed"), &json!("merged")]);
}

#[tokio::test]
async fn a_merge_records_its_own_events_with_new_ids_before_a_later_label() {
    // Given the pull request of acme/public
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let pull = read(&alice, &format!("{REPO}/pulls/1")).await;
    let issue = read(&alice, &format!("{REPO}/issues/1")).await;

    // When it is merged and then labeled, in the same second
    let merged = alice
        .call_json(Method::PUT, &format!("{REPO}/pulls/1/merge"), &json!({}))
        .await;
    assert_eq!(merged.status, StatusCode::OK);
    let labeled = alice
        .post(
            &format!("{REPO}/issues/1/labels"),
            &json!({"labels": ["bug"]}),
        )
        .await;
    assert_eq!(labeled.status, StatusCode::OK);
    let events = read(&alice, &format!("{REPO}/issues/events")).await;
    let on_pull = read(&alice, &format!("{REPO}/issues/1/events")).await;

    // Then the label lists first, and merged and closed have event IDs of their own that grow
    // in the order they happened, as GitHub's do
    let all = events.as_array().unwrap();
    let id_of = |name: &str| {
        all.iter()
            .find(|e| e["event"] == json!(name))
            .map(|e| number_of(&e["id"]))
            .unwrap()
    };
    assert_eq!(all[0]["event"], json!("labeled"));
    assert!(id_of("merged") < id_of("closed"));
    assert!(id_of("closed") < id_of("labeled"));
    for name in ["merged", "closed"] {
        assert_ne!(id_of(name), number_of(&pull["id"]));
        assert_ne!(id_of(name), number_of(&issue["id"]));
    }
    let names: Vec<&Value> = on_pull
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["event"])
        .filter(|e| *e != &json!("referenced"))
        .collect();
    assert_eq!(
        names,
        [&json!("merged"), &json!("closed"), &json!("labeled")]
    );
}

async fn empty_commit_on(gh: &GoGithub, branch: &str, onto: &str) -> Value {
    let base = read(gh, &format!("{REPO}/git/ref/heads/{onto}")).await;
    let sha = base["object"]["sha"].clone();
    let commit = read(
        gh,
        &format!("{REPO}/git/commits/{}", sha.as_str().unwrap_or_default()),
    )
    .await;
    let made = made(
        gh,
        &format!("{REPO}/git/commits"),
        &json!({"message": "empty", "tree": commit["tree"]["sha"], "parents": [sha]}),
    )
    .await;
    let moved = gh
        .call_json(
            Method::PATCH,
            &format!("{REPO}/git/refs/heads/{branch}"),
            &json!({"sha": made["sha"], "force": true}),
        )
        .await;
    assert_eq!(moved.status, StatusCode::OK, "{}", moved.json());
    made["sha"].clone()
}

#[tokio::test]
async fn a_merge_that_leaves_the_base_where_it_was_keeps_the_ids_it_listed() {
    // Given a pull request whose head adds only an empty commit, merged by rebase, which
    // leaves the base where it was
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    empty_commit_on(&alice, "develop", "main").await;
    let pull = made(
        &alice,
        &format!("{REPO}/pulls"),
        &json!({"title": "empty", "head": "develop", "base": "main"}),
    )
    .await;
    let number = number_of(&pull["number"]);
    let merged = alice
        .call_json(
            Method::PUT,
            &format!("{REPO}/pulls/{number}/merge"),
            &json!({"merge_method": "rebase"}),
        )
        .await;
    assert_eq!(merged.status, StatusCode::OK, "{}", merged.json());
    let before = read(&alice, &format!("{REPO}/issues/{number}/events")).await;

    // When the head moves to the base's commit, which is the merge commit, and the base moves
    // later
    let base = read(&alice, &format!("{REPO}/git/ref/heads/main")).await;
    let head_moved = alice
        .call_json(
            Method::PATCH,
            &format!("{REPO}/git/refs/heads/develop"),
            &json!({"sha": base["object"]["sha"], "force": true}),
        )
        .await;
    assert_eq!(head_moved.status, StatusCode::OK);
    let after_head = read(&alice, &format!("{REPO}/issues/{number}/events")).await;
    server.clock.advance(60);
    empty_commit_on(&alice, "main", "main").await;
    let after = read(&alice, &format!("{REPO}/issues/{number}/events")).await;

    // Then every event ID listed before still reads, and the list is unchanged
    assert_eq!(after_head, before);
    assert_eq!(after, before);
    for event in before.as_array().unwrap() {
        let one = alice
            .get(&format!("{REPO}/issues/events/{}", event["id"]))
            .await;
        assert_eq!(one.status, StatusCode::OK, "{}", event["event"]);
    }
}

#[tokio::test]
async fn an_unchanged_event_answers_not_modified_since_its_creation() {
    // Given a labeled issue
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let (number, _) = issue_with_comments(&alice, 0).await;
    let labeled = alice
        .post(
            &format!("{REPO}/issues/{number}/labels"),
            &json!({"labels": ["bug"]}),
        )
        .await;
    assert_eq!(labeled.status, StatusCode::OK);
    let events = read(&alice, &format!("{REPO}/issues/events")).await;
    let path = format!("{REPO}/issues/events/{}", events[0]["id"]);
    let first = alice.get(&path).await;
    server.clock.advance(60);

    // When it is read again with its Last-Modified in If-Modified-Since
    let mut since = HeaderMap::new();
    since.insert(
        IF_MODIFIED_SINCE,
        HeaderValue::from_str(first.header("last-modified")).unwrap(),
    );
    let again = alice.call_headers(Method::GET, &path, since).await;

    // Then it answers 304
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn one_comment_of_an_issue_is_pinned_and_each_pin_and_unpin_sends_a_webhook() {
    // Given an issue with two comments
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let (number, comments) = issue_with_comments(&alice, 2).await;
    let pin = |id: i64| format!("{REPO}/issues/comments/{id}/pin");
    let pinned_at = server.clock.now();

    // When alice pins the first, then the second, pins the second again, and unpins it twice
    let first = put(&alice, &pin(comments[0])).await;
    let issue_first = read(&alice, &format!("{REPO}/issues/{number}")).await;
    let second = put(&alice, &pin(comments[1])).await;
    let repeat = put(&alice, &pin(comments[1])).await;
    let issue_second = read(&alice, &format!("{REPO}/issues/{number}")).await;
    let first_after = read(&alice, &format!("{REPO}/issues/comments/{}", comments[0])).await;
    let listed = read(&alice, &format!("{REPO}/issues/{number}/comments")).await;
    let unpinned = delete(&alice, &pin(comments[1])).await;
    let unpinned_again = delete(&alice, &pin(comments[1])).await;
    let issue_none = read(&alice, &format!("{REPO}/issues/{number}")).await;

    // Then the issue holds the one pinned comment, and each change sends its action
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(first.json()["pin"]["pinned_by"]["id"], json!(ALICE_ID));
    assert_eq!(first.json()["pin"]["pinned_at"], json!(pinned_at));
    assert_eq!(issue_first["pinned_comment"]["id"], json!(comments[0]));
    assert_eq!(issue_first["pinned_comment"]["pin"], first.json()["pin"]);
    assert_eq!(second.status, StatusCode::OK);
    assert_eq!(repeat.status, StatusCode::OK);
    assert_eq!(repeat.json(), second.json());
    assert_eq!(issue_second["pinned_comment"]["id"], json!(comments[1]));
    assert_eq!(first_after["pin"], Value::Null);
    let pins: Vec<Value> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["pin"].clone())
        .collect();
    assert_eq!(pins, [Value::Null, second.json()["pin"].clone()]);
    assert_eq!(unpinned.status, StatusCode::NO_CONTENT);
    assert_eq!(unpinned_again.status, StatusCode::NO_CONTENT);
    assert_eq!(issue_none["pinned_comment"], Value::Null);
    let all = server.deliveries_in_queue_order().await;
    let pinned = sent(&all, "pinned");
    let unpinned = sent(&all, "unpinned");
    let pinned_ids: Vec<Value> = pinned.iter().map(|p| p["comment"]["id"].clone()).collect();
    let unpinned_ids: Vec<Value> = unpinned
        .iter()
        .map(|p| p["comment"]["id"].clone())
        .collect();
    assert_eq!(pinned_ids, [json!(comments[0]), json!(comments[1])]);
    assert_eq!(unpinned_ids, [json!(comments[0]), json!(comments[1])]);
    let order: Vec<(Value, Value)> = all
        .iter()
        .filter(|d| {
            d.header("x-github-hook-installation-target-id") == APP_ID.to_string()
                && d.header("x-github-event") == "issue_comment"
        })
        .map(Delivery::json)
        .filter(|p| p["action"] == json!("pinned") || p["action"] == json!("unpinned"))
        .map(|p| (p["action"].clone(), p["comment"]["id"].clone()))
        .collect();
    assert_eq!(
        order,
        [
            (json!("pinned"), json!(comments[0])),
            (json!("unpinned"), json!(comments[0])),
            (json!("pinned"), json!(comments[1])),
            (json!("unpinned"), json!(comments[1])),
        ]
    );
    assert_eq!(
        pinned[1]["issue"]["pinned_comment"]["id"],
        json!(comments[1])
    );
    assert_eq!(
        pinned[1]["comment"]["pin"]["pinned_by"]["login"],
        json!(ALICE)
    );
    assert_eq!(unpinned[0]["comment"]["pin"], Value::Null);
    assert_eq!(unpinned[1]["issue"]["pinned_comment"], Value::Null);
    assert_eq!(pinned[0]["sender"]["id"], json!(ALICE_ID));
}

#[tokio::test]
async fn a_reader_cannot_pin_and_a_comment_of_a_pull_request_cannot_be_pinned() {
    // Given a comment on an issue and one on a pull request
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let bob = client(&server, BOB_TOKEN);
    let (_, comments) = issue_with_comments(&alice, 1).await;
    let on_pull = made(
        &alice,
        &format!("{REPO}/issues/1/comments"),
        &json!({"body": "on the pull request"}),
    )
    .await;

    // When a reader of the repository pins, and a writer pins the pull request comment
    let by_reader = put(&bob, &format!("{REPO}/issues/comments/{}/pin", comments[0])).await;
    let unpin_by_reader =
        delete(&bob, &format!("{REPO}/issues/comments/{}/pin", comments[0])).await;
    let pull = put(
        &alice,
        &format!("{REPO}/issues/comments/{}/pin", on_pull["id"]),
    )
    .await;
    let unknown = put(&alice, &format!("{REPO}/issues/comments/999999999/pin")).await;

    // Then each is refused and nothing is pinned
    assert_eq!(by_reader.status, StatusCode::FORBIDDEN);
    assert_eq!(unpin_by_reader.status, StatusCode::FORBIDDEN);
    assert_eq!(pull.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    let comment = read(&alice, &format!("{REPO}/issues/comments/{}", comments[0])).await;
    assert_eq!(comment["pin"], Value::Null);
    let pull_comment = read(&alice, &format!("{REPO}/issues/comments/{}", on_pull["id"])).await;
    assert!(pull_comment.get("pin").is_none());
}

#[tokio::test]
async fn deleting_a_pinned_comment_or_its_repository_drops_the_pin() {
    // Given a pinned comment on each of two issues
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let (number, comments) = issue_with_comments(&alice, 1).await;
    let (_, others) = issue_with_comments(&alice, 1).await;
    for id in [comments[0], others[0]] {
        let pinned = put(&alice, &format!("{REPO}/issues/comments/{id}/pin")).await;
        assert_eq!(pinned.status, StatusCode::OK);
    }

    // When the first comment is deleted
    let deleted = delete(&alice, &format!("{REPO}/issues/comments/{}", comments[0])).await;

    // Then its issue has no pinned comment
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let issue = read(&alice, &format!("{REPO}/issues/{number}")).await;
    assert_eq!(issue["pinned_comment"], Value::Null);

    // When the repository is deleted
    let gone = server.admin(Method::DELETE, REPO, None).await;

    // Then no pin of it is left
    assert!(gone.status.is_success());
    let left = server
        .server
        .services()
        .store
        .view(|tx| Ok(tx.table::<PinnedComments>().len()))
        .unwrap();
    assert_eq!(left, 0);
}
