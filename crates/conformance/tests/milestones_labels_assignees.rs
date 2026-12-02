use std::collections::BTreeMap;

use http::header::IF_MODIFIED_SINCE;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use hubdouble_api_issues::{IssueMilestones, MilestoneNumbers, Milestones};
use hubdouble_model::{Clock, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::fixture::{
    ALICE, ALICE_TOKEN, APP_PUBLIC_KEY, BOB, BOB_TOKEN, CAROL, CAROL_TOKEN, ORG, PUBLIC_REPO_ID,
    SSO_ORG, SSO_ORG_ID, WEBHOOK_SECRET, WEBHOOK_URL_ENV,
};
use hubdouble_testkit::validate::webhook_payload;
use hubdouble_testkit::{Answer, Delivery, GoGithub, TestServer};
use serde_json::{Value, json};

const EVENTS_APP_ID: i64 = 4003;
const EVENTS_INSTALLATION_ID: i64 = 5003;
const EVENTS_APP_TOKEN: &str = "ghs_eventsapp00000000000000000000000000";
const OWN_REPO_ID: i64 = 3003;
const REPO: &str = "repos/acme/public";
const PRIVATE: &str = "repos/acme/private";
const OWN: &str = "repos/alice/own";
const TEAM_REPO_ID: i64 = 3004;
const GUARDED_REPO_ID: i64 = 3005;
const TEAM: &str = "repos/acme/team";
const REVIEWED_REPO_ID: i64 = 3006;
const REVIEWED: &str = "repos/acme/reviewed";

async fn start() -> TestServer {
    let permissions = json!({"issues": "write", "pull_requests": "write", "metadata": "read"});
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "repository", "id": OWN_REPO_ID, "owner": ALICE, "name": "own",
                      "visibility": "public", "has_issues": true,
                      "files": {"README.md": "# own\n"},
                      "collaborators": [{"login": CAROL, "permission": "triage"}]}),
        )
        .entry(
            json!({"kind": "repository", "id": GUARDED_REPO_ID, "owner": SSO_ORG,
                      "name": "guarded", "visibility": "private", "has_issues": true,
                      "files": {"README.md": "# guarded\n"}}),
        )
        .entry(
            json!({"kind": "repository", "id": TEAM_REPO_ID, "owner": ORG, "name": "team",
                      "visibility": "public", "has_issues": true,
                      "files": {"README.md": "# team\n"},
                      "collaborators": [{"login": BOB, "permission": "read"},
                                        {"login": CAROL, "permission": "triage"}]}),
        )
        .entry(
            json!({"kind": "repository", "id": REVIEWED_REPO_ID, "owner": ORG, "name": "reviewed",
                      "visibility": "public", "has_issues": true,
                      "files": {"README.md": "# reviewed\n"},
                      "commits": [{"branch": "feature", "message": "add the feature",
                                   "files": {"feature.txt": "feature\n"}}],
                      "collaborators": [{"login": BOB, "permission": "write"}]}),
        )
        .entry(
            json!({"kind": "app", "id": EVENTS_APP_ID, "slug": "events-app", "owner": ORG,
                      "public_key": APP_PUBLIC_KEY,
                      "webhook": {"url": format!("{{{{env \"{WEBHOOK_URL_ENV}\"}}}}"),
                                  "secret": WEBHOOK_SECRET},
                      "permissions": permissions,
                      "events": ["milestone", "label", "issues", "pull_request"]}),
        )
        .entry(json!({"kind": "installation", "id": EVENTS_INSTALLATION_ID,
                      "app": "events-app", "account": ORG, "repository_selection": "all",
                      "permissions": permissions}))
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
                token: EVENTS_APP_TOKEN.to_owned(),
                kind: TokenKind::Installation,
                app_id: Some(EVENTS_APP_ID),
                installation_id: Some(EVENTS_INSTALLATION_ID),
                user_id: None,
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: now,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("add the installation token: {e:?}"));
    server
}

fn client(server: &TestServer, token: &str) -> GoGithub {
    GoGithub::new(server).with_token(token)
}

fn as_alice(server: &TestServer) -> GoGithub {
    client(server, ALICE_TOKEN)
}

async fn patch(gh: &GoGithub, path: &str, body: &Value) -> Answer {
    gh.call_json(Method::PATCH, path, body).await
}

async fn put(gh: &GoGithub, path: &str, body: &Value) -> Answer {
    gh.call_json(Method::PUT, path, body).await
}

async fn delete(gh: &GoGithub, path: &str) -> Answer {
    gh.call(Method::DELETE, path).await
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

fn column(list: &Value, member: &str) -> Vec<Value> {
    list.as_array()
        .unwrap_or_else(|| panic!("not a list: {list}"))
        .iter()
        .map(|item| item[member].clone())
        .collect()
}

fn error(answer: &Answer) -> (Value, Value, Value) {
    let e = &answer.json()["errors"][0];
    (e["resource"].clone(), e["field"].clone(), e["code"].clone())
}

fn sent(all: &[Delivery], event: &str, action: &str) -> Vec<Value> {
    all.iter()
        .filter(|d| {
            d.header("x-github-hook-installation-target-id") == EVENTS_APP_ID.to_string()
                && d.header("x-github-event") == event
        })
        .map(|d| (d, d.json()))
        .filter(|(_, p)| p["action"] == json!(action))
        .map(|(d, p)| {
            if let Err(errors) = webhook_payload(event, Some(action), &p) {
                panic!("{event}.{action} breaks octokit's schema: {errors:?}");
            }
            assert!(d.signed_with(WEBHOOK_SECRET));
            p
        })
        .collect()
}

#[tokio::test]
async fn a_milestone_is_created_edited_closed_reopened_and_deleted_with_a_webhook_for_each() {
    // Given a writer of acme/public
    let server = start().await;
    let alice = as_alice(&server);
    let path = format!("{REPO}/milestones");

    // When the writer creates a milestone, edits it, closes it, opens it again and deletes it
    let first = alice
        .post(
            &path,
            &json!({"title": "v1", "description": "first", "due_on": "2027-01-10T00:00:00Z"}),
        )
        .await;
    let again = alice.post(&path, &json!({"title": "v1"})).await;
    let untitled = alice.post(&path, &json!({"description": "no title"})).await;
    let by_reader = client(&server, BOB_TOKEN)
        .post(&path, &json!({"title": "v2"}))
        .await;
    let one = format!("{path}/1");
    let edited = patch(
        &alice,
        &one,
        &json!({"title": "v1.0", "description": "the first", "due_on": null}),
    )
    .await;
    server.clock.advance(60);
    let closed = patch(&alice, &one, &json!({"state": "closed"})).await;
    let unchanged = patch(&alice, &one, &json!({"state": "closed"})).await;
    let reopened = patch(
        &alice,
        &one,
        &json!({"state": "open", "due_on": "2027-02-01T00:00:00Z"}),
    )
    .await;
    let got = alice.get(&one).await;
    let deleted = delete(&alice, &one).await;
    let gone = alice.get(&one).await;
    let next = made(&alice, &path, &json!({"title": "v1"})).await;

    // Then each write answers as GitHub documents it and a deleted number is not used again
    assert_eq!(first.status, StatusCode::CREATED);
    let created = first.json();
    assert_eq!(created["number"], json!(1));
    assert_eq!(created["state"], json!("open"));
    assert_eq!(created["creator"]["login"], json!(ALICE));
    assert_eq!(created["due_on"], json!("2027-01-10T00:00:00Z"));
    assert_eq!(created["open_issues"], json!(0));
    assert_eq!(created["closed_issues"], json!(0));
    assert!(
        first
            .header("location")
            .ends_with("/repos/acme/public/milestones/1")
    );
    assert!(
        created["html_url"]
            .as_str()
            .is_some_and(|u| u.ends_with("/acme/public/milestone/1"))
    );
    assert_eq!(again.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        error(&again),
        (json!("Milestone"), json!("title"), json!("already_exists"))
    );
    assert_eq!(untitled.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        error(&untitled),
        (json!("Milestone"), json!("title"), json!("missing_field"))
    );
    assert_eq!(by_reader.status, StatusCode::FORBIDDEN);
    assert_eq!(edited.status, StatusCode::OK);
    assert_eq!(edited.json()["title"], json!("v1.0"));
    assert_eq!(edited.json()["due_on"], Value::Null);
    assert_eq!(closed.json()["state"], json!("closed"));
    assert_eq!(closed.json()["closed_at"], closed.json()["updated_at"]);
    assert_eq!(unchanged.json()["updated_at"], closed.json()["updated_at"]);
    assert_eq!(reopened.json()["state"], json!("open"));
    assert_eq!(reopened.json()["closed_at"], Value::Null);
    assert_eq!(got.json()["title"], json!("v1.0"));
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    assert_eq!(next["number"], json!(2));

    // And each change sends its milestone event
    let all = server.deliveries_in_queue_order().await;
    let created = sent(&all, "milestone", "created");
    assert_eq!(created.len(), 2);
    assert_eq!(created[0]["milestone"]["title"], json!("v1"));
    assert_eq!(created[0]["sender"]["login"], json!(ALICE));
    let edited = sent(&all, "milestone", "edited");
    assert_eq!(edited.len(), 2);
    assert_eq!(edited[1]["changes"]["due_on"]["from"], json!(""));
    assert_eq!(edited[0]["changes"]["title"]["from"], json!("v1"));
    assert_eq!(edited[0]["changes"]["description"]["from"], json!("first"));
    assert_eq!(
        edited[0]["changes"]["due_on"]["from"],
        json!("2027-01-10T00:00:00Z")
    );
    assert_eq!(edited[0]["milestone"]["title"], json!("v1.0"));
    let closed = sent(&all, "milestone", "closed");
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0]["milestone"]["state"], json!("closed"));
    let opened = sent(&all, "milestone", "opened");
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0]["milestone"]["state"], json!("open"));
    let deleted = sent(&all, "milestone", "deleted");
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0]["milestone"]["number"], json!(1));
}

#[tokio::test]
async fn a_milestone_refuses_a_due_date_that_names_no_day_or_leaves_years_0_to_9999() {
    // Given a writer of acme/public and a milestone
    let server = start().await;
    let alice = as_alice(&server);
    let path = format!("{REPO}/milestones");
    made(&alice, &path, &json!({"title": "v1"})).await;

    // When a milestone is written with the 31st of February or a time outside years 0 to 9999
    let due_on = json!("2027-02-31T00:00:00Z");
    let created = alice
        .post(&path, &json!({"title": "v2", "due_on": due_on}))
        .await;
    let edited = patch(&alice, &format!("{path}/1"), &json!({"due_on": due_on})).await;
    let past_9999 = alice
        .post(
            &path,
            &json!({"title": "v3", "due_on": "9999-12-31T23:59:59-01:00"}),
        )
        .await;
    let bad_offset = alice
        .post(
            &path,
            &json!({"title": "v5", "due_on": "2028-01-01T00:00:00+00:60"}),
        )
        .await;
    let before_0000 = alice
        .post(
            &path,
            &json!({"title": "v4", "due_on": "0000-01-01T00:00:00+01:00"}),
        )
        .await;

    // Then each write is refused on `due_on`
    for answer in [&created, &edited, &past_9999, &before_0000, &bad_offset] {
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            error(answer),
            (json!("Milestone"), json!("due_on"), json!("invalid"))
        );
    }
}

#[tokio::test]
async fn a_milestone_counts_its_issues_and_a_deleted_milestone_leaves_them() {
    // Given a milestone with one issue opened in it and one moved into it
    let server = start().await;
    let alice = as_alice(&server);
    made(
        &alice,
        &format!("{REPO}/milestones"),
        &json!({"title": "v1"}),
    )
    .await;
    made(
        &alice,
        &format!("{REPO}/milestones"),
        &json!({"title": "v2"}),
    )
    .await;
    let issues = format!("{REPO}/issues");
    let opened = made(&alice, &issues, &json!({"title": "in", "milestone": 1})).await;
    made(&alice, &issues, &json!({"title": "moved"})).await;
    made(&alice, &issues, &json!({"title": "outside"})).await;
    let by_reader = made(
        &client(&server, BOB_TOKEN),
        &issues,
        &json!({"title": "reader", "milestone": 1}),
    )
    .await;
    let moved = patch(&alice, &format!("{issues}/2"), &json!({"milestone": "1"})).await;

    // When one of them closes, and the lists filter by milestone
    patch(&alice, &format!("{issues}/1"), &json!({"state": "closed"})).await;
    let counted = read(&alice, &format!("{REPO}/milestones/1")).await;
    let inside = read(&alice, &format!("{issues}?milestone=1&state=all")).await;
    let prefixed = read(&alice, &format!("{issues}?milestone=1x&state=all")).await;
    let by_prefix = read(&alice, &format!("{REPO}/milestones/1x")).await;
    let without = read(&alice, &format!("{issues}?milestone=none&state=all")).await;
    let with_any = read(&alice, &format!("{issues}?milestone=*&state=all")).await;
    let absent = alice.get(&format!("{issues}?milestone=9")).await;
    let unknown = patch(&alice, &format!("{issues}/3"), &json!({"milestone": 9})).await;

    // Then the milestone counts the open and the closed issue, and each list holds its issues
    assert_eq!(opened["milestone"]["number"], json!(1));
    assert_eq!(opened["milestone"]["open_issues"], json!(1));
    assert_eq!(by_reader["milestone"], Value::Null);
    assert_eq!(moved.status, StatusCode::OK);
    assert_eq!(moved.json()["milestone"]["title"], json!("v1"));
    assert_eq!(counted["open_issues"], json!(1));
    assert_eq!(counted["closed_issues"], json!(1));
    assert_eq!(column(&inside, "number"), [json!(2), json!(1)]);
    assert_eq!(prefixed, inside);
    assert_eq!(by_prefix["number"], json!(1));
    assert_eq!(column(&without, "number"), [json!(4), json!(3)]);
    assert_eq!(column(&with_any, "number"), [json!(2), json!(1)]);
    assert_eq!(absent.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        error(&absent),
        (json!("Issue"), json!("milestone"), json!("invalid"))
    );
    assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        error(&unknown),
        (json!("Issue"), json!("milestone"), json!("invalid"))
    );

    // When an issue moves to another milestone, another leaves its milestone, and the first
    // milestone is deleted
    let swapped = patch(&alice, &format!("{issues}/2"), &json!({"milestone": 2})).await;
    let left = patch(&alice, &format!("{issues}/2"), &json!({"milestone": null})).await;
    let deleted = delete(&alice, &format!("{REPO}/milestones/1")).await;
    let kept = read(&alice, &format!("{issues}/1")).await;
    let events = read(&alice, &format!("{issues}/2/events")).await;

    // Then the issues stay without a milestone, with their events and webhooks
    assert_eq!(swapped.json()["milestone"]["number"], json!(2));
    assert_eq!(left.json()["milestone"], Value::Null);
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(kept["milestone"], Value::Null);
    assert_eq!(kept["state"], json!("closed"));
    assert_eq!(
        column(&events, "event"),
        [
            json!("milestoned"),
            json!("demilestoned"),
            json!("milestoned"),
            json!("demilestoned")
        ]
    );
    let titles: Vec<&Value> = events
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["milestone"]["title"])
        .collect();
    assert_eq!(
        titles,
        [&json!("v1"), &json!("v1"), &json!("v2"), &json!("v2")]
    );
    let all = server.deliveries_in_queue_order().await;
    let milestoned = sent(&all, "issues", "milestoned");
    assert_eq!(milestoned.len(), 3);
    assert_eq!(milestoned[0]["issue"]["number"], json!(1));
    assert_eq!(milestoned[0]["milestone"]["title"], json!("v1"));
    assert_eq!(milestoned[0]["issue"]["milestone"]["number"], json!(1));
    let demilestoned = sent(&all, "issues", "demilestoned");
    assert_eq!(demilestoned.len(), 2);
    assert_eq!(demilestoned[1]["milestone"]["title"], json!("v2"));
    assert_eq!(demilestoned[1]["issue"]["milestone"], Value::Null);
    assert_eq!(demilestoned[0]["milestone"]["title"], json!("v1"));
    assert_eq!(demilestoned[0]["issue"]["milestone"], Value::Null);
}

#[tokio::test]
async fn milestones_list_by_state_due_date_and_completeness() {
    // Given an open milestone without a due date, two with due dates, and a closed one
    let server = start().await;
    let alice = as_alice(&server);
    let path = format!("{REPO}/milestones");
    made(
        &alice,
        &path,
        &json!({"title": "late", "due_on": "2027-03-01T00:00:00Z"}),
    )
    .await;
    made(&alice, &path, &json!({"title": "undated"})).await;
    made(
        &alice,
        &path,
        &json!({"title": "soon", "due_on": "2027-01-01T00:00:00Z"}),
    )
    .await;
    made(&alice, &path, &json!({"title": "done", "state": "closed"})).await;
    let issues = format!("{REPO}/issues");
    made(&alice, &issues, &json!({"title": "a", "milestone": 1})).await;
    made(&alice, &issues, &json!({"title": "b", "milestone": 1})).await;
    made(&alice, &issues, &json!({"title": "c", "milestone": 3})).await;
    patch(&alice, &format!("{issues}/1"), &json!({"state": "closed"})).await;
    patch(&alice, &format!("{issues}/3"), &json!({"state": "closed"})).await;
    server.clock.advance(60);
    patch(
        &alice,
        &format!("{path}/2"),
        &json!({"description": "later"}),
    )
    .await;

    // When the list is read with each state, sort and direction
    let numbers =
        async |query: &str| column(&read(&alice, &format!("{path}{query}")).await, "number");
    let default = numbers("").await;
    let descending = numbers("?direction=desc").await;
    let closed = numbers("?state=closed").await;
    let all = numbers("?state=all").await;
    let complete = numbers("?sort=completeness").await;
    let most_complete = numbers("?sort=completeness&direction=desc").await;
    let other_state = numbers("?state=bogus").await;
    let by_number = numbers("?sort=number&direction=desc").await;
    let by_title = numbers("?sort=title&direction=desc").await;
    let by_update = numbers("?sort=updated&direction=asc").await;
    let by_other = numbers("?sort=bogus&direction=asc").await;
    let by_blank = numbers("?sort=&direction=asc").await;
    let paged = alice.get(&format!("{path}?per_page=1")).await;

    // Then open milestones come by default, those without a due date first, completeness
    // orders by the share of closed issues, and number, title and update time order as named
    assert_eq!(default, [json!(2), json!(3), json!(1)]);
    assert_eq!(descending, [json!(1), json!(3), json!(2)]);
    assert_eq!(closed, [json!(4)]);
    assert_eq!(all, [json!(2), json!(4), json!(3), json!(1)]);
    assert_eq!(complete, [json!(2), json!(1), json!(3)]);
    assert_eq!(most_complete, [json!(3), json!(1), json!(2)]);
    assert_eq!(other_state, default);
    assert_eq!(by_number, [json!(3), json!(2), json!(1)]);
    assert_eq!(by_title, [json!(2), json!(3), json!(1)]);
    assert_eq!(by_update, [json!(1), json!(3), json!(2)]);
    assert_eq!(by_other, by_update);
    assert_eq!(by_blank, [json!(2), json!(3), json!(1)]);
    assert_eq!(column(&paged.json(), "number"), [json!(2)]);
    assert!(paged.header("link").contains("rel=\"next\""));
}

#[tokio::test]
async fn a_milestone_lists_the_labels_of_its_issues_once_each() {
    // Given a milestone whose two issues share one label, and an issue outside it
    let server = start().await;
    let alice = as_alice(&server);
    made(
        &alice,
        &format!("{REPO}/milestones"),
        &json!({"title": "v1"}),
    )
    .await;
    let issues = format!("{REPO}/issues");
    for label in ["zeta", "alpha", "other"] {
        made(&alice, &format!("{REPO}/labels"), &json!({"name": label})).await;
    }
    made(
        &alice,
        &issues,
        &json!({"title": "a", "milestone": 1, "labels": ["alpha", "zeta"]}),
    )
    .await;
    made(
        &alice,
        &issues,
        &json!({"title": "b", "milestone": 1, "labels": ["alpha", "new"]}),
    )
    .await;
    made(&alice, &issues, &json!({"title": "c", "labels": ["other"]})).await;

    // When the labels of the milestone are listed
    let labels = read(&alice, &format!("{REPO}/milestones/1/labels")).await;
    let absent = alice.get(&format!("{REPO}/milestones/7/labels")).await;

    // Then each label of its issues is there once, in the order the issues first use them
    assert_eq!(
        column(&labels, "name"),
        [json!("zeta"), json!("alpha"), json!("new")]
    );
    assert_eq!(absent.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_label_is_read_without_case_and_a_deleted_label_leaves_its_issues() {
    // Given a label on an issue
    let server = start().await;
    let alice = as_alice(&server);
    made(
        &alice,
        &format!("{REPO}/labels"),
        &json!({"name": "Bug", "color": "d73a4a", "description": "broken"}),
    )
    .await;
    patch(
        &alice,
        &format!("{REPO}/labels/Bug"),
        &json!({"color": "ff0000"}),
    )
    .await;
    made(
        &alice,
        &format!("{REPO}/issues"),
        &json!({"title": "a", "labels": ["Bug", "kept"]}),
    )
    .await;
    patch(
        &alice,
        &format!("{REPO}/labels/kept"),
        &json!({"description": "stays"}),
    )
    .await;

    // When the label is read, then deleted
    let got = alice.get(&format!("{REPO}/labels/bug")).await;
    let absent = alice.get(&format!("{REPO}/labels/nope")).await;
    let by_reader = delete(&client(&server, BOB_TOKEN), &format!("{REPO}/labels/Bug")).await;
    let deleted = delete(&alice, &format!("{REPO}/labels/Bug")).await;
    let again = delete(&alice, &format!("{REPO}/labels/Bug")).await;
    let gone = alice.get(&format!("{REPO}/labels/Bug")).await;
    let issue = read(&alice, &format!("{REPO}/issues/1")).await;

    // Then the read finds it by any case, and the issue keeps only its other label
    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.json()["name"], json!("Bug"));
    assert_eq!(got.json()["color"], json!("ff0000"));
    assert_eq!(absent.status, StatusCode::NOT_FOUND);
    assert_eq!(by_reader.status, StatusCode::FORBIDDEN);
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(again.status, StatusCode::NOT_FOUND);
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    assert_eq!(column(&issue["labels"], "name"), [json!("kept")]);

    // And the label events name the label, and no issue event follows the deletion
    let all = server.deliveries_in_queue_order().await;
    let created = sent(&all, "label", "created");
    assert_eq!(column(&json!(created), "action").len(), 2);
    assert_eq!(created[0]["label"]["name"], json!("Bug"));
    let edited = sent(&all, "label", "edited");
    assert_eq!(edited[0]["changes"]["color"]["from"], json!("d73a4a"));
    assert_eq!(edited[1]["changes"]["description"]["from"], json!(""));
    let deleted = sent(&all, "label", "deleted");
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0]["label"]["name"], json!("Bug"));
    assert_eq!(sent(&all, "issues", "unlabeled"), Vec::<Value>::new());
}

#[tokio::test]
async fn the_labels_of_an_issue_are_listed_replaced_and_removed() {
    // Given an issue with two labels
    let server = start().await;
    let alice = as_alice(&server);
    made(
        &alice,
        &format!("{REPO}/issues"),
        &json!({"title": "a", "labels": ["one", "two"]}),
    )
    .await;
    let labels = format!("{REPO}/issues/1/labels");

    // When its labels are listed, replaced in each body form, and removed
    let listed = read(&alice, &labels).await;
    let replaced = put(&alice, &labels, &json!({"labels": ["two", "three"]})).await;
    let as_array = put(&alice, &labels, &json!([{"name": "three"}, "four"])).await;
    let not_names = put(&alice, &labels, &json!({"labels": [1]})).await;
    let by_reader = put(
        &client(&server, BOB_TOKEN),
        &labels,
        &json!({"labels": ["x"]}),
    )
    .await;
    let removed = delete(&alice, &format!("{labels}/THREE")).await;
    let not_on_it = delete(&alice, &format!("{labels}/one")).await;
    let no_such = delete(&alice, &format!("{labels}/nope")).await;
    let no_issue = alice.get(&format!("{REPO}/issues/99/labels")).await;
    let cleared = delete(&alice, &labels).await;
    let after = read(&alice, &labels).await;
    let emptied = put(&alice, &labels, &json!({"labels": []})).await;

    // Then each answer holds the labels the issue is left with
    assert_eq!(column(&listed, "name"), [json!("one"), json!("two")]);
    assert_eq!(replaced.status, StatusCode::OK);
    assert_eq!(
        column(&replaced.json(), "name"),
        [json!("two"), json!("three")]
    );
    assert_eq!(
        column(&as_array.json(), "name"),
        [json!("three"), json!("four")]
    );
    assert_eq!(not_names.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(by_reader.status, StatusCode::FORBIDDEN);
    assert_eq!(removed.status, StatusCode::OK);
    assert_eq!(column(&removed.json(), "name"), [json!("four")]);
    assert_eq!(not_on_it.status, StatusCode::NOT_FOUND);
    assert_eq!(no_such.status, StatusCode::NOT_FOUND);
    assert_eq!(no_issue.status, StatusCode::NOT_FOUND);
    assert_eq!(cleared.status, StatusCode::NO_CONTENT);
    assert_eq!(after, json!([]));
    assert_eq!(emptied.status, StatusCode::OK);
    assert_eq!(emptied.json(), json!([]));

    // And each label that came or went sends its issue event
    let all = server.deliveries_in_queue_order().await;
    let names = |payloads: &[Value]| -> Vec<Value> {
        payloads
            .iter()
            .map(|p| p["label"]["name"].clone())
            .collect()
    };
    let labeled = sent(&all, "issues", "labeled");
    assert_eq!(
        names(&labeled),
        [json!("one"), json!("two"), json!("three"), json!("four")]
    );
    let unlabeled = sent(&all, "issues", "unlabeled");
    assert_eq!(
        names(&unlabeled),
        [json!("one"), json!("two"), json!("three"), json!("four")]
    );
    assert_eq!(unlabeled[3]["issue"]["labels"], json!([]));
}

#[tokio::test]
async fn a_milestone_answers_304_until_it_or_one_of_its_issues_changes() {
    // Given a milestone with an open issue
    let server = start().await;
    let alice = as_alice(&server);
    made(
        &alice,
        &format!("{REPO}/milestones"),
        &json!({"title": "v1"}),
    )
    .await;
    made(
        &alice,
        &format!("{REPO}/issues"),
        &json!({"title": "a", "milestone": 1}),
    )
    .await;
    let path = format!("{REPO}/milestones/1");

    // When the read is repeated with the time of its `Last-Modified`, before and after the
    // issue closes
    let first = alice.get(&path).await;
    let mut since = HeaderMap::new();
    since.insert(
        IF_MODIFIED_SINCE,
        HeaderValue::from_str(first.header("last-modified")).unwrap(),
    );
    let unchanged = alice.call_headers(Method::GET, &path, since.clone()).await;
    server.clock.advance(60);
    alice
        .post(
            &format!("{REPO}/issues/1/assignees"),
            &json!({"assignees": [ALICE]}),
        )
        .await;
    let assigned = alice.call_headers(Method::GET, &path, since.clone()).await;
    server.clock.advance(60);
    patch(
        &alice,
        &format!("{REPO}/issues/1"),
        &json!({"state": "closed"}),
    )
    .await;
    let changed = alice.call_headers(Method::GET, &path, since).await;

    // Then the milestone answers 304 while it and the state of its issues are as they were,
    // also after an assignee change, and the close gives new counts and a new time
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);
    assert_eq!(assigned.status, StatusCode::NOT_MODIFIED);
    assert_eq!(changed.status, StatusCode::OK);
    assert_eq!(changed.json()["closed_issues"], json!(1));
    assert_ne!(changed.json()["updated_at"], first.json()["updated_at"]);
}

#[tokio::test]
async fn a_renamed_repository_ends_the_304_of_its_milestones_and_issues() {
    // Given a milestone with an issue, read by repository ID
    let server = start().await;
    let alice = as_alice(&server);
    made(
        &alice,
        &format!("{REPO}/milestones"),
        &json!({"title": "v1"}),
    )
    .await;
    made(
        &alice,
        &format!("{REPO}/issues"),
        &json!({"title": "a", "milestone": 1}),
    )
    .await;
    let milestone = format!("repositories/{PUBLIC_REPO_ID}/milestones/1");
    let issue = format!("repositories/{PUBLIC_REPO_ID}/issues/1");
    let since = |answer: &Answer| {
        let mut headers = HeaderMap::new();
        headers.insert(
            IF_MODIFIED_SINCE,
            HeaderValue::from_str(answer.header("last-modified")).unwrap(),
        );
        headers
    };
    let first_milestone = alice.get(&milestone).await;
    let first_issue = alice.get(&issue).await;

    // When the repository is renamed in a later second and both are read again
    server.clock.advance(60);
    patch(&alice, REPO, &json!({"name": "renamed"})).await;
    let milestone_again = alice
        .call_headers(Method::GET, &milestone, since(&first_milestone))
        .await;
    let issue_again = alice
        .call_headers(Method::GET, &issue, since(&first_issue))
        .await;

    // Then both answer with their new URLs instead of 304
    assert_eq!(milestone_again.status, StatusCode::OK);
    assert_eq!(issue_again.status, StatusCode::OK);
    assert!(
        milestone_again.json()["url"]
            .as_str()
            .is_some_and(|u| u.contains("/acme/renamed/"))
    );
}

#[tokio::test]
async fn an_issue_answers_304_until_its_milestone_changes() {
    // Given an issue in a milestone
    let server = start().await;
    let alice = as_alice(&server);
    made(
        &alice,
        &format!("{REPO}/milestones"),
        &json!({"title": "v1"}),
    )
    .await;
    made(
        &alice,
        &format!("{REPO}/issues"),
        &json!({"title": "a", "milestone": 1}),
    )
    .await;
    let path = format!("{REPO}/issues/1");

    // When the issue is read again with the time of its `Last-Modified`, before and after
    // the milestone gets a new title
    let first = alice.get(&path).await;
    let mut since = HeaderMap::new();
    since.insert(
        IF_MODIFIED_SINCE,
        HeaderValue::from_str(first.header("last-modified")).unwrap(),
    );
    let unchanged = alice.call_headers(Method::GET, &path, since.clone()).await;
    server.clock.advance(60);
    patch(
        &alice,
        &format!("{REPO}/milestones/1"),
        &json!({"title": "v2"}),
    )
    .await;
    let changed = alice.call_headers(Method::GET, &path, since).await;

    // Then the read answers 304 only while the milestone is as it was
    assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);
    assert_eq!(changed.status, StatusCode::OK);
    assert_eq!(changed.json()["milestone"]["title"], json!("v2"));
}

#[tokio::test]
async fn an_issue_answers_200_after_its_label_or_milestone_is_changed_or_deleted() {
    // Given an issue with a label and a milestone
    let server = start().await;
    let alice = as_alice(&server);
    made(
        &alice,
        &format!("{REPO}/milestones"),
        &json!({"title": "v1"}),
    )
    .await;
    made(
        &alice,
        &format!("{REPO}/issues"),
        &json!({"title": "a", "milestone": 1, "labels": ["one"]}),
    )
    .await;
    let path = format!("{REPO}/issues/1");
    let conditional = async || {
        let read = alice.get(&path).await;
        let mut since = HeaderMap::new();
        since.insert(
            IF_MODIFIED_SINCE,
            HeaderValue::from_str(read.header("last-modified")).unwrap(),
        );
        server.clock.advance(60);
        since
    };

    // When the label gets a new name, the label is deleted, and the milestone is deleted,
    // each after a read whose time the next read sends
    let since = conditional().await;
    patch(
        &alice,
        &format!("{REPO}/labels/one"),
        &json!({"new_name": "uno"}),
    )
    .await;
    let renamed = alice.call_headers(Method::GET, &path, since).await;
    let since = conditional().await;
    delete(&alice, &format!("{REPO}/labels/uno")).await;
    let unlabeled = alice.call_headers(Method::GET, &path, since).await;
    let since = conditional().await;
    delete(&alice, &format!("{REPO}/milestones/1")).await;
    let demilestoned = alice.call_headers(Method::GET, &path, since).await;

    // Then each read answers the issue as it is now
    assert_eq!(renamed.status, StatusCode::OK);
    assert_eq!(column(&renamed.json()["labels"], "name"), [json!("uno")]);
    assert_eq!(unlabeled.status, StatusCode::OK);
    assert_eq!(unlabeled.json()["labels"], json!([]));
    assert_eq!(demilestoned.status, StatusCode::OK);
    assert_eq!(demilestoned.json()["milestone"], Value::Null);
}

#[tokio::test]
async fn a_reset_drops_the_milestones_and_keeps_their_numbers_counting() {
    // Given a milestone made after the seed
    let server = start().await;
    let alice = as_alice(&server);
    let path = format!("{REPO}/milestones");
    made(&alice, &path, &json!({"title": "v1"})).await;

    // When the state is reset and a milestone is made again
    let reset = server.admin(Method::POST, "reset", None).await;
    let after = read(&alice, &format!("{path}?state=all")).await;
    let next = made(&alice, &path, &json!({"title": "v1"})).await;

    // Then the old milestone is gone and its number is not given out again
    assert!(reset.status.is_success(), "{}", reset.status);
    assert_eq!(after, json!([]));
    assert_eq!(next["number"], json!(2));
}

#[tokio::test]
async fn a_triager_applies_the_labels_of_the_repository_and_creates_none() {
    // Given acme/team with one label and an issue, and carol, who triages there
    let server = start().await;
    let alice = as_alice(&server);
    let carol = client(&server, CAROL_TOKEN);
    made(&alice, &format!("{TEAM}/labels"), &json!({"name": "known"})).await;
    made(&alice, &format!("{TEAM}/issues"), &json!({"title": "a"})).await;
    let labels = format!("{TEAM}/issues/1/labels");

    // When the triager sets and adds a label that exists and labels that do not
    let set = put(&carol, &labels, &json!({"labels": ["known", "new"]})).await;
    let added = carol.post(&labels, &json!({"labels": ["other"]})).await;
    let by_writer = alice.post(&labels, &json!({"labels": ["other"]})).await;
    let of_repository = read(&alice, &format!("{TEAM}/labels")).await;

    // Then the issue gets the label that exists, and only the writer creates one
    assert_eq!(set.status, StatusCode::OK);
    assert_eq!(column(&set.json(), "name"), [json!("known")]);
    assert_eq!(added.status, StatusCode::OK);
    assert_eq!(column(&added.json(), "name"), [json!("known")]);
    assert_eq!(
        column(&by_writer.json(), "name"),
        [json!("known"), json!("other")]
    );
    assert_eq!(
        column(&of_repository, "name"),
        [json!("known"), json!("other")]
    );
}

#[tokio::test]
async fn assignees_are_listed_checked_added_and_removed() {
    // Given acme/team, where bob reads and carol triages, and acme/public, where neither has
    // a role, each with an issue by bob
    let server = start().await;
    let alice = as_alice(&server);
    let bob = client(&server, BOB_TOKEN);
    made(&bob, &format!("{TEAM}/issues"), &json!({"title": "by bob"})).await;
    made(&bob, &format!("{REPO}/issues"), &json!({"title": "by bob"})).await;
    let assignees = format!("{TEAM}/issues/1/assignees");

    // When the available assignees are listed and checked
    let available = read(&alice, &format!("{TEAM}/assignees")).await;
    let can = alice.get(&format!("{TEAM}/assignees/{CAROL}")).await;
    let cannot = alice.get(&format!("{REPO}/assignees/{BOB}")).await;
    let nobody = alice.get(&format!("{TEAM}/assignees/nobody")).await;
    let organization = alice.get(&format!("{TEAM}/assignees/{ORG}")).await;
    let on_issue = alice.get(&format!("{assignees}/{BOB}")).await;
    let author = alice.get(&format!("{REPO}/issues/1/assignees/{BOB}")).await;
    made(
        &bob,
        &format!("{REPO}/issues/1/comments"),
        &json!({"body": "mine"}),
    )
    .await;
    let commenter = alice.get(&format!("{REPO}/issues/1/assignees/{BOB}")).await;
    let elsewhere = alice.get(&format!("{REPO}/assignees/{BOB}")).await;
    let no_issue = alice
        .get(&format!("{TEAM}/issues/99/assignees/{ALICE}"))
        .await;

    // Then only an account with a role in the repository can be assigned, also to an issue
    // that another account wrote
    assert_eq!(
        column(&available, "login"),
        [json!(ALICE), json!(BOB), json!(CAROL)]
    );
    assert_eq!(can.status, StatusCode::NO_CONTENT);
    assert_eq!(cannot.status, StatusCode::NOT_FOUND);
    assert_eq!(nobody.status, StatusCode::NOT_FOUND);
    assert_eq!(on_issue.status, StatusCode::NO_CONTENT);
    assert_eq!(author.status, StatusCode::NOT_FOUND);
    assert_eq!(commenter.status, StatusCode::NO_CONTENT);
    assert_eq!(elsewhere.status, StatusCode::NOT_FOUND);
    assert_eq!(no_issue.status, StatusCode::NOT_FOUND);
    assert_eq!(organization.status, StatusCode::NOT_FOUND);

    // When a triager adds assignees, a reader tries to, and a writer removes one
    let added = client(&server, CAROL_TOKEN)
        .post(
            &assignees,
            &json!({"assignees": [ALICE, {"login": BOB},
                                  {"login": CAROL, "suggest": true}, "nobody"]}),
        )
        .await;
    let by_reader = bob.post(&assignees, &json!({"assignees": [CAROL]})).await;
    let removed = alice
        .call_json(
            Method::DELETE,
            &assignees,
            &json!({"assignees": [ALICE, CAROL, "nobody"]}),
        )
        .await;
    let not_an_object = alice
        .call_json(Method::DELETE, &assignees, &json!([[BOB]]))
        .await;
    let not_logins = alice
        .call_json(Method::DELETE, &assignees, &json!({"assignees": [17]}))
        .await;
    let as_objects = alice
        .call_json(
            Method::DELETE,
            &assignees,
            &json!({"assignees": [{"login": BOB}]}),
        )
        .await;
    let events = read(&alice, &format!("{TEAM}/issues/1/events")).await;

    // Then the assignable accounts are assigned, a suggestion and an unknown login are left
    // out, and a reader changes nothing
    assert_eq!(added.status, StatusCode::CREATED);
    assert_eq!(
        column(&added.json()["assignees"], "login"),
        [json!(ALICE), json!(BOB)]
    );
    assert_eq!(by_reader.status, StatusCode::CREATED);
    assert_eq!(by_reader.json()["assignees"], added.json()["assignees"]);
    assert_eq!(removed.status, StatusCode::OK);
    assert_eq!(not_an_object.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        error(&not_logins),
        (json!("Issue"), json!("assignees"), json!("invalid"))
    );
    assert_eq!(as_objects.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        error(&as_objects),
        (json!("Issue"), json!("assignees"), json!("invalid"))
    );
    assert_eq!(column(&removed.json()["assignees"], "login"), [json!(BOB)]);
    assert_eq!(
        column(&events, "event"),
        [json!("assigned"), json!("assigned"), json!("unassigned")]
    );
    let all = server.deliveries_in_queue_order().await;
    let assigned = sent(&all, "issues", "assigned");
    assert_eq!(assigned.len(), 2);
    assert_eq!(assigned[1]["assignee"]["login"], json!(BOB));
    let unassigned = sent(&all, "issues", "unassigned");
    assert_eq!(unassigned.len(), 1);
    assert_eq!(unassigned[0]["assignee"]["login"], json!(ALICE));
    assert_eq!(
        column(&unassigned[0]["issue"]["assignees"], "login"),
        [json!(BOB)]
    );
}

#[tokio::test]
async fn a_refused_reopen_keeps_its_answer_and_the_body_beside_an_unknown_milestone() {
    // Given a merged pull request
    let server = start().await;
    let alice = as_alice(&server);
    let pull = made(
        &alice,
        &format!("{REPO}/pulls"),
        &json!({"title": "feature", "head": "feature", "base": "main"}),
    )
    .await;
    let number = pull["number"].clone();
    let merged = put(&alice, &format!("{REPO}/pulls/{number}/merge"), &json!({})).await;
    assert_eq!(merged.status, StatusCode::OK, "{}", merged.json());

    // When an edit reopens it, sets a body and names a milestone that does not exist
    let path = format!("{REPO}/issues/{number}");
    let edited = patch(
        &alice,
        &path,
        &json!({"state": "open", "body": "new body", "milestone": 999}),
    )
    .await;
    let after = read(&alice, &path).await;

    // Then the answer is the refused reopen, and the body is kept
    assert_eq!(edited.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(edited.json()["errors"][0]["field"], json!("state"));
    assert_eq!(after["body"], json!("new body"));
    assert_eq!(after["milestone"], Value::Null);
}

#[tokio::test]
async fn a_pull_request_sends_pull_request_events_for_its_assignees_and_milestone() {
    // Given a pull request and a milestone in acme/public
    let server = start().await;
    let alice = as_alice(&server);
    made(
        &alice,
        &format!("{REPO}/milestones"),
        &json!({"title": "v1"}),
    )
    .await;
    let pull = made(
        &alice,
        &format!("{REPO}/pulls"),
        &json!({"title": "feature", "head": "feature", "base": "main"}),
    )
    .await;
    let number = pull["number"].clone();
    let issue = format!("{REPO}/issues/{number}");

    // When it gets an assignee and a milestone, and loses both
    let assigned = alice
        .post(
            &format!("{issue}/assignees"),
            &json!({"assignees": [ALICE]}),
        )
        .await;
    let milestoned = patch(&alice, &issue, &json!({"milestone": 1})).await;
    let counted = read(&alice, &format!("{REPO}/milestones/1")).await;
    let unassigned = alice
        .call_json(
            Method::DELETE,
            &format!("{issue}/assignees"),
            &json!({"assignees": [ALICE]}),
        )
        .await;
    let demilestoned = patch(&alice, &issue, &json!({"milestone": null})).await;

    // Then the issue form of the pull request shows them, and the milestone counts it
    assert_eq!(assigned.status, StatusCode::CREATED);
    assert_eq!(assigned.json()["assignee"]["login"], json!(ALICE));
    assert_eq!(milestoned.json()["milestone"]["number"], json!(1));
    assert_eq!(counted["open_issues"], json!(1));
    assert_eq!(unassigned.json()["assignees"], json!([]));
    assert_eq!(demilestoned.json()["milestone"], Value::Null);

    // And each change sends a pull_request event and no issues event
    let all = server.deliveries_in_queue_order().await;
    let sent_assigned = sent(&all, "pull_request", "assigned");
    assert_eq!(sent_assigned.len(), 1);
    assert_eq!(sent_assigned[0]["number"], number);
    assert_eq!(sent_assigned[0]["assignee"]["login"], json!(ALICE));
    let sent_unassigned = sent(&all, "pull_request", "unassigned");
    assert_eq!(sent_unassigned.len(), 1);
    assert_eq!(sent_unassigned[0]["pull_request"]["assignees"], json!([]));
    let sent_milestoned = sent(&all, "pull_request", "milestoned");
    assert_eq!(sent_milestoned.len(), 1);
    assert_eq!(sent_milestoned[0]["milestone"]["title"], json!("v1"));
    assert_eq!(
        sent_milestoned[0]["pull_request"]["milestone"]["number"],
        json!(1)
    );
    let sent_demilestoned = sent(&all, "pull_request", "demilestoned");
    assert_eq!(sent_demilestoned.len(), 1);
    assert_eq!(sent_demilestoned[0]["milestone"]["title"], json!("v1"));
    assert_eq!(
        sent_demilestoned[0]["pull_request"]["milestone"]["number"],
        json!(1)
    );
    assert_eq!(sent(&all, "issues", "assigned"), Vec::<Value>::new());
    assert_eq!(sent(&all, "issues", "milestoned"), Vec::<Value>::new());
}

async fn titles(gh: &GoGithub, path: &str) -> String {
    let list = read(gh, path).await;
    let names: Vec<String> = list
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {list}"))
        .iter()
        .map(|i| {
            format!(
                "{}#{}",
                i["repository"]["full_name"].as_str().unwrap_or("?"),
                i["number"]
            )
        })
        .collect();
    names.join(" ")
}

#[tokio::test]
async fn closing_an_issue_subscribes_the_user_to_it() {
    // Given an issue that another user opened in the user's repository
    let server = start().await;
    let alice = as_alice(&server);
    let carol = client(&server, CAROL_TOKEN);
    let theirs = made(
        &carol,
        &format!("{OWN}/issues"),
        &json!({"title": "theirs"}),
    )
    .await;
    let before = titles(&alice, "user/issues?filter=subscribed&state=all").await;

    // When the user closes it
    patch(
        &alice,
        &format!("{OWN}/issues/{}", theirs["number"]),
        &json!({"state": "closed"}),
    )
    .await;

    // Then the subscribed filter lists it, as GitHub's default subscriptions say
    let after = titles(&alice, "user/issues?filter=subscribed&state=all").await;
    assert_eq!(before, "");
    assert_eq!(after, format!("alice/own#{}", theirs["number"]));
}

#[tokio::test]
async fn a_review_request_subscribes_the_requested_user_to_the_pull_request() {
    // Given a pull request that an organization member did not take part in
    let server = start().await;
    let alice = as_alice(&server);
    let bob = client(&server, BOB_TOKEN);
    let pull = made(
        &alice,
        &format!("{REVIEWED}/pulls"),
        &json!({"title": "feature", "head": "feature", "base": "main"}),
    )
    .await;
    let before = titles(&bob, "orgs/acme/issues?filter=subscribed&state=all").await;

    // When the author asks the member for a review
    made(
        &alice,
        &format!("{REVIEWED}/pulls/{}/requested_reviewers", pull["number"]),
        &json!({"reviewers": [BOB]}),
    )
    .await;

    // Then the subscribed filter lists the pull request for the member
    let after = titles(&bob, "orgs/acme/issues?filter=subscribed&state=all").await;
    assert_eq!(before, "");
    assert_eq!(after, format!("acme/reviewed#{}", pull["number"]));
}

#[tokio::test]
async fn the_issue_lists_split_the_label_filter_at_commas_without_trimming() {
    // Given an open issue with the label bug
    let server = start().await;
    let alice = as_alice(&server);
    made(
        &alice,
        &format!("{REPO}/issues"),
        &json!({"title": "mine", "labels": ["bug"]}),
    )
    .await;

    // When the user lists issues with label filters of commas and spaces
    let plain = titles(&alice, "issues?filter=all&labels=bug").await;
    let trailing_comma = titles(&alice, "issues?filter=all&labels=bug,").await;
    let spaced = titles(&alice, "issues?filter=all&labels=%20bug").await;
    let blank_between = titles(&alice, "issues?filter=all&labels=bug,,bug").await;
    let in_repo = read(&alice, &format!("{REPO}/issues?labels=bug,")).await;
    let in_repo_spaced = read(&alice, &format!("{REPO}/issues?labels=bug,%20bug")).await;

    // Then a trailing comma drops out, and a space or an empty name between commas finds nothing
    assert_eq!(plain, "acme/public#1");
    assert_eq!(trailing_comma, plain);
    assert_eq!(spaced, "");
    assert_eq!(blank_between, "");
    assert_eq!(in_repo[0]["number"], json!(1));
    assert_eq!(in_repo_spaced, json!([]));
}

#[tokio::test]
async fn the_issue_lists_across_repositories_follow_the_filter_and_the_callers_repositories() {
    // Given issues in an organization's public and private repository and in a user's own
    // repository, some assigned to the user
    let server = start().await;
    let alice = as_alice(&server);
    let carol = client(&server, CAROL_TOKEN);
    let assigned = json!({"title": "mine", "assignees": [ALICE], "labels": ["bug"]});
    made(&alice, &format!("{REPO}/issues"), &assigned).await;
    server.clock.advance(60);
    made(
        &alice,
        &format!("{REPO}/issues"),
        &json!({"title": "created"}),
    )
    .await;
    server.clock.advance(60);
    made(&alice, &format!("{PRIVATE}/issues"), &assigned).await;
    server.clock.advance(60);
    made(&alice, &format!("{OWN}/issues"), &assigned).await;
    server.clock.advance(60);
    made(
        &carol,
        &format!("{OWN}/issues"),
        &json!({"title": "for alice", "body": "@alice please look"}),
    )
    .await;
    server.clock.advance(60);
    let pull = made(
        &alice,
        &format!("{REPO}/pulls"),
        &json!({"title": "feature", "head": "feature", "base": "main"}),
    )
    .await;
    alice
        .post(
            &format!("{REPO}/issues/{}/assignees", pull["number"]),
            &json!({"assignees": [ALICE]}),
        )
        .await;
    patch(
        &alice,
        &format!("{OWN}/issues/1"),
        &json!({"state": "closed"}),
    )
    .await;

    // When the user lists issues across every repository, their own, and the organization's
    let everywhere = titles(&alice, "issues").await;
    let no_pulls = titles(&alice, "issues?pulls=0&direction=asc").await;
    let all_states = titles(&alice, "issues?state=all&owned=true").await;
    let created = titles(&alice, "issues?filter=created&orgs=true").await;
    let mentioned = titles(&alice, "issues?filter=mentioned").await;
    let everything = titles(&alice, "issues?filter=all&labels=bug").await;
    let own = titles(&alice, "user/issues?state=all").await;
    let org = titles(&alice, "orgs/acme/issues").await;
    let org_all = titles(&alice, "orgs/acme/issues?filter=repos&state=bogus").await;
    let collaborator = titles(&carol, "user/issues?filter=all&state=all").await;
    let outside_orgs = titles(&alice, "issues?filter=all&orgs=off").await;
    let nowhere = titles(
        &alice,
        "issues?filter=all&collab=true&orgs=false&owned=false",
    )
    .await;
    let counted = read(&alice, "issues?per_page=1").await;
    let typed = titles(&alice, "orgs/acme/issues?filter=all&type=Bug").await;
    let org_no_pulls = titles(&alice, "orgs/acme/issues?pulls=f").await;
    let since_last = titles(&alice, "issues?filter=created&since=2026-01-01T00:05:00Z").await;
    let after_last = titles(&alice, "issues?filter=created&since=2026-01-01T00:05:00.5Z").await;
    let own_narrowed = titles(&alice, "user/issues?state=all&collab=0").await;

    // Then each list holds the issues of its repositories that the filter keeps, newest first
    assert_eq!(everywhere, "acme/public#3 acme/private#1 acme/public#1");
    assert_eq!(no_pulls, "acme/public#1 acme/private#1");
    assert_eq!(
        all_states,
        "acme/public#3 alice/own#1 acme/private#1 acme/public#1"
    );
    assert_eq!(
        created,
        "acme/public#3 acme/private#1 acme/public#2 acme/public#1"
    );
    assert_eq!(mentioned, "alice/own#2");
    assert_eq!(everything, "acme/private#1 acme/public#1");
    assert_eq!(own, "alice/own#1");
    assert_eq!(org, "acme/public#3 acme/private#1 acme/public#1");
    assert_eq!(
        org_all,
        "acme/public#3 acme/private#1 acme/public#2 acme/public#1"
    );
    assert_eq!(collaborator, "alice/own#2 alice/own#1 acme/private#1");
    assert_eq!(outside_orgs, "");
    assert_eq!(nowhere, "");
    assert_eq!(counted[0]["repository"]["open_issues_count"], json!(3));
    assert_eq!(typed, "");
    assert_eq!(org_no_pulls, "acme/private#1 acme/public#1");
    assert_eq!(since_last, "acme/public#3");
    assert_eq!(after_last, "");
    assert_eq!(own_narrowed, "");
}

#[tokio::test]
async fn the_issue_lists_across_repositories_refuse_bad_filters_and_callers_outside() {
    // Given a member of acme, a user outside it, and an installation
    let server = start().await;
    let alice = as_alice(&server);
    let carol = client(&server, CAROL_TOKEN);

    // When a list gets a value it does not know, or a caller it does not serve
    let bad_type = alice.get("orgs/acme/issues?type=no-such-type").await;
    let any_type = alice.get("orgs/acme/issues?type=*").await;
    let typed_list = alice.get("issues?type=Bug").await;
    let typed_own = alice.get("user/issues?type=none").await;
    let empty = alice
        .get("issues?filter=all&labels=nothing&per_page=1&page=2")
        .await;
    let no_milestones = alice
        .get(&format!("{REPO}/milestones?page=2&per_page=25"))
        .await;
    let bad_filter = alice.get("issues?filter=bogus").await;
    let bad_since = alice.get("user/issues?since=garbage").await;
    let outsider = carol.get("orgs/acme/issues").await;
    let no_org = alice.get("orgs/nobody/issues").await;
    let without_sso = alice.get(&format!("orgs/{SSO_ORG}/issues")).await;
    let too_deep = alice.get("issues?per_page=100&page=301").await;
    let deepest = alice.get("issues?per_page=100&page=300").await;
    let partial = alice.get("issues?filter=all").await;
    let whole = carol.get("issues?filter=all").await;
    let installation = client(&server, EVENTS_APP_TOKEN).get("issues").await;

    // Then the value is a validation error, the organization is hidden, and the
    // installation is refused
    assert_eq!(empty.status, StatusCode::OK);
    assert_eq!(empty.json(), json!([]));
    assert_eq!(empty.header("link"), "");
    assert_eq!(no_milestones.json(), json!([]));
    assert_eq!(no_milestones.header("link"), "");
    assert_eq!(bad_type.status, StatusCode::UNPROCESSABLE_ENTITY);
    for answer in [&any_type, &typed_list, &typed_own] {
        assert_eq!(
            error(answer),
            (json!("Issue"), json!("type"), json!("invalid"))
        );
    }
    assert_eq!(
        error(&bad_type),
        (json!("Issue"), json!("type"), json!("invalid"))
    );
    assert_eq!(bad_filter.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        error(&bad_filter),
        (json!("Issue"), json!("filter"), json!("invalid"))
    );
    assert_eq!(bad_since.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(outsider.status, StatusCode::NOT_FOUND);
    assert_eq!(no_org.status, StatusCode::NOT_FOUND);
    assert_eq!(without_sso.status, StatusCode::FORBIDDEN);
    assert!(without_sso.header("x-github-sso").starts_with("required"));
    assert_eq!(too_deep.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(deepest.status, StatusCode::OK);
    assert_eq!(partial.status, StatusCode::OK);
    assert_eq!(
        partial.header("x-github-sso"),
        format!("partial-results; organizations={SSO_ORG_ID}")
    );
    assert_eq!(whole.header("x-github-sso"), "");
    assert_eq!(installation.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn deleting_a_repository_drops_its_milestones() {
    // Given a milestone with an issue in acme/public
    let server = start().await;
    let alice = as_alice(&server);
    made(
        &alice,
        &format!("{REPO}/milestones"),
        &json!({"title": "v1"}),
    )
    .await;
    made(
        &alice,
        &format!("{REPO}/issues"),
        &json!({"title": "in", "milestone": 1}),
    )
    .await;
    let rows = || {
        server
            .server
            .services()
            .store
            .view(|tx| {
                Ok((
                    tx.table::<Milestones>().in_repo(PUBLIC_REPO_ID).count(),
                    tx.table::<IssueMilestones>()
                        .in_repo(PUBLIC_REPO_ID)
                        .count(),
                    tx.table::<MilestoneNumbers>()
                        .get(PUBLIC_REPO_ID)
                        .map(|n| n.last),
                ))
            })
            .unwrap_or_else(|e| panic!("{e}"))
    };
    assert_eq!(rows(), (1, 1, Some(1)));

    // When the repository is deleted
    let deleted = server
        .admin(Method::DELETE, "repos/acme/public", None)
        .await;

    // Then no milestone of it is left, and only its last number stays
    assert!(deleted.status.is_success(), "{}", deleted.status);
    assert_eq!(rows(), (0, 0, Some(1)));

    // And a reset that brings the repository back does not give that number out again
    let reset = server.admin(Method::POST, "reset", None).await;
    let next = made(
        &alice,
        &format!("{REPO}/milestones"),
        &json!({"title": "v1"}),
    )
    .await;
    assert!(reset.status.is_success(), "{}", reset.status);
    assert_eq!(next["number"], json!(2));
}
