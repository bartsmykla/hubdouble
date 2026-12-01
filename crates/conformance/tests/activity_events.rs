use std::collections::BTreeMap;

use http::Method;
use hubdouble_model::{
    ApiError, Clock, RepoRole, Team, TeamMember, TeamPrivacy, TeamRepo, TeamRole, Timestamp, Token,
    TokenKind, Visibility, node_id,
};
use hubdouble_store::{Accounts, ActivityEvents, Repos, Teams, Tokens};
use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const ALICE_APP_TOKEN: &str = "ghu_alice_without_organization_events";
const ALICE_OAUTH_TOKEN: &str = "gho_alice_without_sso";
const ALICE_PUBLIC_REPO_TOKEN: &str = "ghp_alice_with_only_public_repo";
const DAY: i64 = 24 * 60 * 60;

async fn start() -> TestServer {
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .start()
        .await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            for (token, kind, app_id, scopes) in [
                (
                    ALICE_APP_TOKEN,
                    TokenKind::User,
                    Some(fixture::APP_ID),
                    vec![],
                ),
                (
                    ALICE_PUBLIC_REPO_TOKEN,
                    TokenKind::Personal,
                    None,
                    vec!["public_repo".to_owned()],
                ),
            ] {
                let id = tx.next_id();
                tx.table_mut::<Tokens>().insert(Token {
                    id,
                    token: token.into(),
                    kind,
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

fn in_repo(events: &[Value], name: &str) -> usize {
    events.iter().filter(|e| e["repo"]["name"] == name).count()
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

async fn feed(client: &GoGithub, path: &str) -> Vec<Value> {
    let body = ok(&client.get(path).await, path);
    body.as_array().cloned().unwrap_or_default()
}

fn types(events: &[Value]) -> Vec<&str> {
    events.iter().filter_map(|e| e["type"].as_str()).collect()
}

fn ids(events: &[Value]) -> Vec<&str> {
    events.iter().filter_map(|e| e["id"].as_str()).collect()
}

async fn act(server: &TestServer) -> (Value, Value) {
    let alice = GoGithub::new(server).with_token(fixture::ALICE_TOKEN);
    let main = ok(
        &alice.get("repos/acme/public/git/ref/heads/main").await,
        "main",
    );
    ok(
        &alice
            .post(
                "repos/acme/public/git/refs",
                &json!({"ref": "refs/heads/topic", "sha": main["object"]["sha"]}),
            )
            .await,
        "push",
    );
    let issue = ok(
        &alice
            .post("repos/acme/public/issues", &json!({"title": "Track it"}))
            .await,
        "issue",
    );
    let pull = ok(
        &alice
            .post(
                "repos/acme/public/pulls",
                &json!({"title": "Ship it", "head": "feature", "base": "main"}),
            )
            .await,
        "pull",
    );
    ok(
        &alice
            .post("repos/acme/private/issues", &json!({"title": "Secret"}))
            .await,
        "private issue",
    );
    (issue, pull)
}

#[tokio::test]
async fn a_push_an_issue_and_a_pull_request_reach_the_repository_user_and_org_feeds() {
    // Given alice pushes a branch, opens an issue and a pull request in the public repository
    let server = start().await;
    let (issue, pull) = act(&server).await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let anonymous = GoGithub::new(&server);

    // When the repository's events are read
    let events = feed(&anonymous, "repos/acme/public/events").await;

    // Then they are newest first, with the event types and payloads of the events API
    assert_eq!(
        types(&events)[..4],
        [
            "PullRequestEvent",
            "IssuesEvent",
            "CreateEvent",
            "PushEvent"
        ]
    );
    let [pr, opened, create, push] = &events[..4] else {
        panic!("{events:?}");
    };
    assert_eq!(pr["payload"]["action"], "opened");
    assert_eq!(pr["payload"]["number"], pull["number"]);
    assert_eq!(pr["payload"]["pull_request"]["head"]["ref"], "feature");
    assert_eq!(opened["payload"]["issue"]["number"], issue["number"]);
    assert_eq!(create["payload"]["ref"], "topic");
    assert_eq!(create["payload"]["full_ref"], "refs/heads/topic");
    assert_eq!(push["payload"]["ref"], "refs/heads/topic");
    assert_eq!(push["payload"]["repository_id"], fixture::PUBLIC_REPO_ID);
    for event in &events[..4] {
        assert_eq!(event["actor"]["login"], "alice");
        assert_eq!(event["repo"]["name"], "acme/public");
        assert_eq!(event["org"]["login"], "acme");
        assert_eq!(event["public"], true);
    }

    // And the same events reach alice's, the org's, the network's and the public feeds
    let newest: Vec<&str> = ids(&events)[..4].to_vec();
    for path in [
        "users/alice/events/public",
        "orgs/acme/events",
        "networks/acme/public/events",
        "events",
    ] {
        let other = feed(&anonymous, path).await;
        let other_ids = ids(&other);
        assert!(
            newest.iter().all(|id| other_ids.contains(id)),
            "{path}: {other_ids:?}"
        );
    }
    let dashboard = feed(&alice, "users/alice/events/orgs/acme").await;
    assert!(ids(&dashboard).contains(&newest[0]));
}

#[tokio::test]
async fn an_issue_in_the_feed_has_no_closed_by_status_or_association_and_a_comment_keeps_pin_and_minimized()
 {
    // Given alice opened, commented on and closed an issue, and commented on a pull request
    let server = start().await;
    let (issue, pull) = act(&server).await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    for number in [&issue["number"], &pull["number"]] {
        ok(
            &alice
                .post(
                    &format!("repos/acme/public/issues/{number}/comments"),
                    &json!({"body": "noted"}),
                )
                .await,
            "comment",
        );
    }
    ok(
        &alice
            .call_json(
                Method::PATCH,
                &format!("repos/acme/public/issues/{}", issue["number"]),
                &json!({"state": "closed"}),
            )
            .await,
        "close",
    );

    // When the repository's events are read
    let events = feed(&alice, "repos/acme/public/events").await;

    // Then no issue of an IssuesEvent or IssueCommentEvent has `closed_by`, `status` or
    // `author_association`, and each comment keeps `minimized` and, on an issue, `pin`, as
    // GH Archive payloads of 2026-11-30 show
    let mut issues = 0;
    let mut comments = Vec::new();
    for event in &events {
        let payload = &event["payload"];
        if !matches!(
            event["type"].as_str(),
            Some("IssuesEvent" | "IssueCommentEvent")
        ) {
            continue;
        }
        issues += 1;
        let fields = payload["issue"].as_object().unwrap();
        for dropped in ["closed_by", "status", "author_association"] {
            assert_eq!(fields.get(dropped), None, "{dropped} in {event}");
        }
        if let Some(comment) = payload["comment"].as_object() {
            let on_issue = payload["issue"]["number"] == issue["number"];
            comments.push((
                on_issue,
                comment.get("pin").cloned(),
                comment.get("minimized").cloned(),
                comment.get("author_association").cloned(),
            ));
        }
    }
    assert_eq!(issues, 4, "{events:?}");
    comments.sort_by_key(|c| c.0);
    assert_eq!(
        comments,
        [
            (false, None, Some(Value::Null), None),
            (true, Some(Value::Null), Some(Value::Null), None),
        ]
    );
}

#[tokio::test]
async fn a_submitted_edited_and_dismissed_review_reach_the_feed_as_three_review_events() {
    // Given alice opened a pull request
    let server = start().await;
    let (_, pull) = act(&server).await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let reviews = format!("repos/acme/public/pulls/{}/reviews", pull["number"]);

    // When bob approves it and edits the review, and alice dismisses the review
    let review = ok(
        &bob.post(&reviews, &json!({"event": "APPROVE", "body": "Fine"}))
            .await,
        "submit",
    );
    let path = format!("{reviews}/{}", review["id"]);
    ok(
        &bob.call_json(Method::PUT, &path, &json!({"body": "Fine by me"}))
            .await,
        "edit",
    );
    ok(
        &alice
            .call_json(
                Method::PUT,
                &format!("{path}/dismissals"),
                &json!({"message": "Stale"}),
            )
            .await,
        "dismiss",
    );

    // Then the feed holds a created, an updated and a dismissed review event, newest first
    let events = feed(&GoGithub::new(&server), "repos/acme/public/events").await;
    let found: Vec<(&str, &str)> = events[..3]
        .iter()
        .map(|e| {
            (
                e["type"].as_str().unwrap_or_default(),
                e["payload"]["action"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            ("PullRequestReviewEvent", "dismissed"),
            ("PullRequestReviewEvent", "updated"),
            ("PullRequestReviewEvent", "created"),
        ]
    );
    let states: Vec<&Value> = events[..3]
        .iter()
        .map(|e| &e["payload"]["review"]["state"])
        .collect();
    assert_eq!(
        states,
        [&json!("dismissed"), &json!("approved"), &json!("approved")]
    );
    for event in &events[..3] {
        assert_eq!(event["payload"]["review"]["id"], review["id"]);
        assert_eq!(event["payload"]["pull_request"]["number"], pull["number"]);
        assert_eq!(
            event["payload"]["review"]["updated_at"],
            event["created_at"]
        );
        assert_eq!(event["payload"]["review"].get("author_association"), None);
    }
}

#[tokio::test]
async fn removing_the_last_label_gives_a_null_label_and_an_empty_list() {
    // Given an issue with the one label bug
    let server = start().await;
    let (issue, _) = act(&server).await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    ok(
        &alice
            .post(
                "repos/acme/public/labels",
                &json!({"name": "bug", "color": "d73a4a"}),
            )
            .await,
        "label",
    );
    let path = format!("repos/acme/public/issues/{}", issue["number"]);
    ok(
        &alice
            .post(&format!("{path}/labels"), &json!({"labels": ["bug"]}))
            .await,
        "add",
    );

    // When alice removes it
    ok(
        &alice
            .call_json(Method::PATCH, &path, &json!({"labels": []}))
            .await,
        "remove",
    );

    // Then the unlabeled event has a null label and no labels, and the labeled one names bug
    let events = feed(&GoGithub::new(&server), "repos/acme/public/events").await;
    let [unlabeled, labeled] = &events[..2] else {
        panic!("{events:?}");
    };
    assert_eq!(unlabeled["payload"]["action"], "unlabeled");
    assert_eq!(unlabeled["payload"].get("label"), Some(&Value::Null));
    assert_eq!(unlabeled["payload"]["labels"], json!([]));
    assert_eq!(labeled["payload"]["action"], "labeled");
    assert_eq!(labeled["payload"]["label"]["name"], "bug");
    assert_eq!(labeled["payload"]["labels"][0]["name"], "bug");
}

fn field_of(items: &Value, field: &str) -> Value {
    items.as_array().map_or_else(Value::default, |a| {
        a.iter().map(|item| item[field].clone()).collect()
    })
}

#[tokio::test]
async fn labels_and_assignees_list_in_the_order_they_were_created_whatever_the_request_order() {
    // Given the label zeta created before alpha, carol who can push, an issue and a pull request
    let server = start().await;
    let answer = server
        .admin(
            Method::PUT,
            "repository/acme/public/collaborators/carol",
            Some(&json!({"permission": "write"})),
        )
        .await;
    assert_eq!(answer.status.as_u16(), 204, "{:?}", answer.body);
    let (issue, pull) = act(&server).await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    for name in ["zeta", "alpha"] {
        ok(
            &alice
                .post("repos/acme/public/labels", &json!({"name": name}))
                .await,
            name,
        );
    }
    let path = format!("repos/acme/public/issues/{}", issue["number"]);
    let pull_path = format!("repos/acme/public/pulls/{}", pull["number"]);

    // When alice gives each alpha and zeta, and carol and alice, in that order
    for number in [&issue["number"], &pull["number"]] {
        ok(
            &alice
                .call_json(
                    Method::PATCH,
                    &format!("repos/acme/public/issues/{number}"),
                    &json!({"labels": ["alpha", "zeta"], "assignees": ["carol", "alice"]}),
                )
                .await,
            "edit",
        );
    }

    // Then the issue, the pull request and every issue feed event list the oldest label and
    // the lowest user id first
    let lists = json!([["zeta", "alpha"], ["alice", "carol"]]);
    for read in [&path, &pull_path] {
        let read = ok(&alice.get(read).await, read);
        assert_eq!(
            json!([
                field_of(&read["labels"], "name"),
                field_of(&read["assignees"], "login")
            ]),
            lists,
            "{read}"
        );
    }
    let events = feed(&GoGithub::new(&server), "repos/acme/public/events").await;
    let changes: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "IssuesEvent" && e["payload"]["action"] != "opened")
        .collect();
    assert_eq!(changes.len(), 4, "{changes:?}");
    for event in changes {
        let p = &event["payload"];
        assert_eq!(
            json!([
                field_of(&p["issue"]["labels"], "name"),
                field_of(&p["issue"]["assignees"], "login")
            ]),
            lists,
            "{p}"
        );
        let (list, item, field, newest) = match p["action"].as_str() {
            Some("labeled") => ("labels", "label", "name", "alpha"),
            Some("assigned") => ("assignees", "assignee", "login", "carol"),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            field_of(&p[list], field),
            field_of(&p["issue"][list], field),
            "{p}"
        );
        assert_eq!(p[item][field], newest, "{p}");
    }
}

#[tokio::test]
async fn private_repository_events_show_only_to_the_user_who_can_see_them() {
    // Given alice opened an issue in the private repository
    let server = start().await;
    act(&server).await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let anonymous = GoGithub::new(&server);
    let private = |events: &[Value]| {
        events
            .iter()
            .filter(|e| e["repo"]["name"] == "acme/private")
            .count()
    };

    // When alice reads her own feeds, and others read the public ones
    let own = feed(&alice, "users/alice/events").await;
    let dashboard = feed(&alice, "users/alice/events/orgs/acme").await;
    let seen_by_bob = feed(&bob, "users/alice/events").await;
    let own_public = feed(&alice, "users/alice/events/public").await;

    // Then only alice's own feeds show the private event, marked as not public
    assert!(private(&own) > 0);
    assert!(private(&dashboard) > 0);
    let newest = own.first().cloned().unwrap_or_default();
    assert_eq!(newest["type"], "IssuesEvent");
    assert_eq!(newest["repo"]["name"], "acme/private");
    assert_eq!(newest["public"], false);
    for (path, events) in [
        ("bob reads alice's events", seen_by_bob),
        ("alice's public events", own_public),
        ("public events", feed(&anonymous, "events").await),
        ("org events", feed(&anonymous, "orgs/acme/events").await),
    ] {
        assert_eq!(private(&events), 0, "{path}");
    }

    // And the private repository's feed and another user's dashboard answer 404
    for (client, path) in [
        (&anonymous, "repos/acme/private/events"),
        (&anonymous, "networks/acme/private/events"),
        (&bob, "users/alice/events/orgs/acme"),
    ] {
        assert_eq!(client.get(path).await.status.as_u16(), 404, "{path}");
    }
}

#[tokio::test]
async fn events_from_before_a_repository_became_public_stay_hidden_from_callers_without_private_access()
 {
    // Given alice opened an issue while the repository was private, and it is then made public
    let server = start().await;
    act(&server).await;
    let publicized = server
        .admin(
            Method::PATCH,
            "repos/acme/private",
            Some(&json!({"private": false, "sender": "alice"})),
        )
        .await;
    assert!(publicized.status.is_success(), "{:?}", publicized.body);
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let public_repo_only = GoGithub::new(&server).with_token(ALICE_PUBLIC_REPO_TOKEN);
    let anonymous = GoGithub::new(&server);
    let issues = |events: &[Value]| {
        events
            .iter()
            .filter(|e| e["type"] == "IssuesEvent")
            .map(|e| e["public"].clone())
            .collect::<Vec<_>>()
    };

    // When the repository's feeds are read by callers with and without private access
    let by_alice = feed(&alice, "repos/acme/private/events").await;
    let own = feed(&alice, "users/alice/events").await;

    // Then a caller who could read the private repository still sees the earlier event
    assert_eq!(issues(&by_alice), [json!(false)]);
    assert!(
        own.iter()
            .any(|e| e["repo"]["name"] == "acme/private" && e["public"] == false)
    );

    // And every other caller sees only the events created while the repository was public
    for (who, client, path) in [
        ("anonymous", &anonymous, "repos/acme/private/events"),
        ("anonymous", &anonymous, "networks/acme/private/events"),
        ("anonymous", &anonymous, "users/alice/events/public"),
        ("anonymous", &anonymous, "events"),
        (
            "public_repo token",
            &public_repo_only,
            "repos/acme/private/events",
        ),
        ("public_repo token", &public_repo_only, "users/alice/events"),
    ] {
        let events = feed(client, path).await;
        assert!(
            events.iter().all(|e| e["public"] == true),
            "{who} {path}: {events:?}"
        );
    }
}

#[tokio::test]
async fn a_child_team_member_and_an_org_admin_receive_the_events_of_repositories_they_can_push_to()
{
    // Given bob is in a child team whose parent team can push to the public repository, alice
    // administers acme, carol opens an issue in the private repository, which she can read,
    // and alice acts in both repositories
    let server = start().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    server
        .server
        .services()
        .store
        .update(|tx| {
            let team = |id: i64, slug: &str| Team {
                id,
                node_id: node_id::entity(node_id::TEAM, id),
                org_id: fixture::ORG_ID,
                name: slug.to_owned(),
                slug: slug.to_owned(),
                description: None,
                privacy: TeamPrivacy::Closed,
                notifications_enabled: true,
                parent_id: None,
                members: Vec::new(),
                repos: Vec::new(),
                created_at: Timestamp::SEED,
                updated_at: Timestamp::SEED,
            };
            let (parent, child) = (tx.next_id(), tx.next_id());
            tx.table_mut::<Teams>().insert(Team {
                repos: vec![TeamRepo {
                    repo_id: fixture::PUBLIC_REPO_ID,
                    role: RepoRole::Write,
                }],
                ..team(parent, "parent")
            })?;
            tx.table_mut::<Teams>().insert(Team {
                parent_id: Some(parent),
                members: vec![TeamMember {
                    user_id: fixture::BOB_ID,
                    role: TeamRole::Member,
                }],
                ..team(child, "child")
            })?;
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));
    let carol = GoGithub::new(&server).with_token(fixture::CAROL_TOKEN);
    ok(
        &carol
            .post("repos/acme/private/issues", &json!({"title": "From carol"}))
            .await,
        "carol's issue",
    );
    act(&server).await;
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);

    // When bob and alice read their received events
    let by_bob = feed(&bob, "users/bob/received_events").await;
    let by_alice = feed(&alice, "users/alice/received_events").await;

    // Then bob receives alice's events in the public repository, and alice receives carol's
    // issue in the private repository
    assert_eq!(
        types(&by_bob)[..4],
        [
            "PullRequestEvent",
            "IssuesEvent",
            "CreateEvent",
            "PushEvent"
        ]
    );
    assert!(
        by_bob.iter().all(|e| e["repo"]["name"] == "acme/public"),
        "{by_bob:?}"
    );
    let from_others: Vec<_> = by_alice
        .iter()
        .map(|e| (&e["type"], &e["repo"]["name"], &e["actor"]["login"]))
        .collect();
    assert_eq!(
        from_others,
        [(
            &json!("IssuesEvent"),
            &json!("acme/private"),
            &json!("carol")
        )]
    );
}

#[tokio::test]
async fn a_collaborator_receives_the_events_of_a_repository_it_can_push_to() {
    // Given carol can push to the public repository, and alice acts in it
    let server = start().await;
    let answer = server
        .admin(
            Method::PUT,
            "repository/acme/public/collaborators/carol",
            Some(&json!({"permission": "write"})),
        )
        .await;
    assert_eq!(answer.status.as_u16(), 204, "{:?}", answer.body);
    act(&server).await;
    let carol = GoGithub::new(&server).with_token(fixture::CAROL_TOKEN);
    let anonymous = GoGithub::new(&server);

    // When carol's received events are read
    let received = feed(&carol, "users/carol/received_events").await;
    let received_public = feed(&anonymous, "users/carol/received_events/public").await;

    // Then they hold alice's events in that repository, and bob, without a role, gets none
    assert_eq!(
        types(&received)[..4],
        [
            "PullRequestEvent",
            "IssuesEvent",
            "CreateEvent",
            "PushEvent"
        ]
    );
    assert_eq!(ids(&received_public), ids(&received));
    assert_eq!(
        feed(&anonymous, "users/bob/received_events").await,
        Vec::<Value>::new()
    );
}

#[tokio::test]
async fn event_feeds_page_newest_first_and_stop_at_300_events() {
    // Given four events in the public repository
    let server = start().await;
    act(&server).await;
    let anonymous = GoGithub::new(&server);
    let all = feed(&anonymous, "repos/acme/public/events").await;

    // When the feed is read two at a time
    let first = anonymous.get("repos/acme/public/events?per_page=2").await;
    let second = feed(&anonymous, "repos/acme/public/events?per_page=2&page=2").await;

    // Then the pages follow each other with a Link header
    let first_page = ok(&first, "first page");
    assert!(first.header("link").contains("rel=\"next\""));
    let paged: Vec<Value> = first_page
        .as_array()
        .into_iter()
        .flatten()
        .chain(&second)
        .cloned()
        .collect();
    assert_eq!(ids(&paged), ids(&all)[..4]);

    // And a page past the 300th event answers 422, as GitHub limits the timeline
    let past = anonymous.get("events?per_page=100&page=4").await;
    assert_eq!(past.status.as_u16(), 422, "{:?}", past.body);
    ok(&anonymous.get("events?per_page=100&page=3").await, "page 3");
}

#[tokio::test]
async fn every_event_feed_sends_the_poll_interval_on_200_and_304() {
    // Given events in the public repository
    let server = start().await;
    act(&server).await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    for path in [
        "events",
        "repos/acme/public/events",
        "networks/acme/public/events",
        "orgs/acme/events",
        "users/alice/events",
        "users/alice/events/public",
        "users/alice/events/orgs/acme",
        "users/alice/received_events",
        "users/alice/received_events/public",
    ] {
        // When the feed is read, then read again with its ETag
        let first = alice.get(path).await;
        let mut unchanged = http::HeaderMap::new();
        unchanged.insert(
            http::header::IF_NONE_MATCH,
            http::HeaderValue::from_str(first.header("etag")).unwrap(),
        );
        let again = alice.call_headers(Method::GET, path, unchanged).await;

        // Then both answers carry the 60 second poll interval GitHub documents
        assert_eq!(first.status.as_u16(), 200, "{path}");
        assert_eq!(first.header("x-poll-interval"), "60", "{path}");
        assert_eq!(again.status.as_u16(), 304, "{path}");
        assert_eq!(again.header("x-poll-interval"), "60", "{path}");
    }
}

#[tokio::test]
async fn the_org_dashboard_needs_the_organization_events_permission() {
    // Given an App user token whose App lacks organization events
    let server = start().await;
    let client = GoGithub::new(&server).with_token(ALICE_APP_TOKEN);

    // When it reads alice's org dashboard
    let answer = client.get("users/alice/events/orgs/acme").await;

    // Then GitHub answers 403 and names the permission
    assert_eq!(answer.status.as_u16(), 403, "{:?}", answer.body);
    assert!(
        answer
            .header("x-accepted-github-permissions")
            .contains("organization_events=read")
    );
}

#[tokio::test]
async fn the_org_dashboard_needs_authentication_but_not_membership() {
    // Given carol, who is not a member of acme
    let server = start().await;
    act(&server).await;
    let carol = GoGithub::new(&server).with_token(fixture::CAROL_TOKEN);

    // When an anonymous caller and carol read their acme dashboards
    let anonymous = GoGithub::new(&server)
        .get("users/alice/events/orgs/acme")
        .await;
    let outsider = carol.get("users/carol/events/orgs/acme").await;

    // Then the anonymous caller is 401, and carol gets the org's public events, as GitHub serves
    assert_eq!(anonymous.status.as_u16(), 401, "{:?}", anonymous.body);
    let events = ok(&outsider, "carol's dashboard");
    assert!(in_repo(events.as_array().map_or(&[], Vec::as_slice), "acme/public") > 0);
}

#[tokio::test]
async fn a_private_event_shows_only_to_a_token_that_still_reaches_its_repository() {
    // Given alice opened an issue in the private repository
    let server = start().await;
    act(&server).await;

    // When she reads her feeds with a token without the repo scope, and with a user token of an
    // App whose installation does not cover the repository
    let mut feeds = Vec::new();
    for token in [ALICE_PUBLIC_REPO_TOKEN, ALICE_APP_TOKEN] {
        let alice = GoGithub::new(&server).with_token(token);
        feeds.push((token, feed(&alice, "users/alice/events").await));
    }
    let alice = GoGithub::new(&server).with_token(ALICE_PUBLIC_REPO_TOKEN);
    feeds.push((
        "dashboard",
        feed(&alice, "users/alice/events/orgs/acme").await,
    ));

    // Then no feed shows the private event, and the public events stay
    for (what, events) in feeds {
        assert_eq!(in_repo(&events, "acme/private"), 0, "{what}");
        assert!(in_repo(&events, "acme/public") > 0, "{what}");
    }
}

async fn publish(server: &TestServer, repo: &str, body: &str) {
    let published = server
        .admin(
            Method::POST,
            "release",
            Some(
                &json!({"repository": format!("acme/{repo}"), "tag_name": "v2.0.0",
                         "name": "Two", "body": body, "author": "alice"}),
            ),
        )
        .await;
    assert!(published.status.is_success(), "{:?}", published.body);
}

async fn release_in_feed(client: &GoGithub, repo: &str) -> Value {
    feed(client, &format!("repos/acme/{repo}/events"))
        .await
        .iter()
        .find(|e| e["type"] == "ReleaseEvent")
        .map_or_else(Value::default, |e| e["payload"]["release"].clone())
}

async fn open_issue(client: &GoGithub, repo: &str) -> Value {
    ok(
        &client
            .post(
                &format!("repos/acme/{repo}/issues"),
                &json!({"title": "Track it"}),
            )
            .await,
        repo,
    )
}

fn issue_link(repo: &str, issue: &Value) -> String {
    let url = &issue["html_url"];
    let number = &issue["number"];
    format!(
        "<a class=\"issue-link js-issue-link\" data-error-text=\"Failed to load title\" \
         data-id=\"{}\" data-permission-text=\"Title is private\" data-url={url} \
         data-hovercard-type=\"issue\" data-hovercard-url=\"/acme/{repo}/issues/{number}/hovercard\" \
         href={url}>#{number}</a>",
        issue["id"]
    )
}

#[tokio::test]
async fn a_published_release_has_a_short_description_in_the_feed_and_none_in_its_webhook() {
    // Given an app that watches releases in acme, and an issue alice opened in the public
    // repository
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "app", "id": 4002, "slug": "watcher", "owner": "acme",
                      "public_key": fixture::APP_PUBLIC_KEY,
                      "webhook": {"url": format!("{{{{env \"{}\"}}}}", fixture::WEBHOOK_URL_ENV),
                                  "secret": fixture::WEBHOOK_SECRET},
                      "permissions": {"contents": "read", "metadata": "read"},
                      "events": ["release"]}),
        )
        .entry(
            json!({"kind": "installation", "id": 5002, "app": "watcher", "account": "acme",
                      "repository_selection": "all"}),
        )
        .start()
        .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let issue = open_issue(&alice, "public").await;
    let web = server.base.clone();

    // When an admin publishes a release whose notes name the issue and alice around a comment
    let body = format!(
        "Fixes #{} for @alice.\n\n<!-- generated -->\n\n**Bold**  note",
        issue["number"]
    );
    publish(&server, "public", &body).await;
    let drained = server.admin(Method::POST, "hooks/drain", None).await;
    let deliveries = server.receiver.received().await;
    let in_feed = release_in_feed(&alice, "public").await;

    // Then the feed's release has GitHub's short description and the webhook's release has none
    assert!(drained.status.is_success(), "{:?}", drained.body);
    let mention = format!(
        "<a class=\"user-mention notranslate\" data-hovercard-type=\"user\" \
         data-hovercard-url=\"/users/alice/hovercard\" data-octo-click=\"hovercard-link-click\" \
         data-octo-dimensions=\"link_type:self\" href=\"{web}/alice\">@alice</a>"
    );
    assert_eq!(
        in_feed["short_description_html"],
        json!(format!(
            "<p>Fixes {} for {mention}.</p> <p><strong>Bold</strong> note</p>",
            issue_link("public", &issue)
        ))
    );
    assert_eq!(in_feed["is_short_description_html_truncated"], json!(false));
    let webhook = deliveries
        .iter()
        .find(|d| d.header("x-github-event") == "release")
        .map_or_else(Value::default, |d| d.json()["release"].clone());
    assert_eq!(webhook["tag_name"], json!("v2.0.0"));
    assert_eq!(webhook.get("short_description_html"), None);
    assert_eq!(webhook.get("is_short_description_html_truncated"), None);
}

#[tokio::test]
async fn a_release_links_an_issue_of_a_private_repository_only_in_that_repository() {
    // Given an issue alice opened in acme's private repository
    let server = start().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let issue = open_issue(&alice, "private").await;
    let number = &issue["number"];

    // When an admin publishes a public release and a private release that both name the issue
    publish(&server, "public", &format!("Fixes acme/private#{number}")).await;
    publish(&server, "private", &format!("Fixes #{number}")).await;
    let public = release_in_feed(&alice, "public").await;
    let private = release_in_feed(&alice, "private").await;

    // Then only the private release links it
    assert_eq!(
        public["short_description_html"],
        json!(format!("<p>Fixes acme/private#{number}</p>"))
    );
    assert_eq!(
        private["short_description_html"],
        json!(format!("<p>Fixes {}</p>", issue_link("private", &issue)))
    );
}

#[tokio::test]
async fn a_release_that_names_a_renamed_repository_links_it_by_its_current_name() {
    // Given acme's public repository renamed to tools
    let server = start().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    ok(
        &server
            .admin(
                Method::PATCH,
                "repos/acme/public",
                Some(&json!({"name": "tools"})),
            )
            .await,
        "rename",
    );

    // When an admin publishes a release whose notes compare tags under the old name
    let web = server.base.clone();
    publish(
        &server,
        "tools",
        &format!("{web}/acme/public/compare/v1...v2"),
    )
    .await;
    let release = release_in_feed(&alice, "tools").await;

    // Then the feed's release links the comparison under the current name
    assert_eq!(
        release["short_description_html"],
        json!(format!(
            "<p><a class=\"commit-link\" href=\"{web}/acme/tools/compare/v1...v2\">\
             <tt>v1...v2</tt></a></p>"
        ))
    );
}

#[tokio::test]
async fn a_public_release_keeps_the_old_name_of_a_repository_renamed_while_private() {
    // Given acme's private repository renamed to secret
    let server = start().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    ok(
        &server
            .admin(
                Method::PATCH,
                "repos/acme/private",
                Some(&json!({"name": "secret"})),
            )
            .await,
        "rename",
    );

    // When an admin publishes a public release whose notes compare tags under the old name
    let web = server.base.clone();
    let old = format!("{web}/acme/private/compare/v1...v2");
    publish(&server, "public", &old).await;
    let release = release_in_feed(&alice, "public").await;

    // Then the comparison keeps its full URL, as for a repository the release cannot name, so
    // the release does not reveal the new name
    assert_eq!(
        release["short_description_html"],
        json!(format!("<p><a href=\"{old}\">{old}</a></p>"))
    );
}

#[tokio::test]
async fn a_seeded_published_release_shows_in_no_feed_at_start_or_after_a_reset() {
    // Given a seed with a published release in the public repository of acme
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "release", "id": 7001, "repository": "acme/public",
                      "tag_name": "v2.0.0", "author": "alice"}),
        )
        .start()
        .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let feeds = [
        "events",
        "repos/acme/public/events",
        "networks/acme/public/events",
        "orgs/acme/events",
        "users/alice/events",
        "users/alice/events/public",
    ];

    for moment in ["start", "reset"] {
        // When she reads every feed
        // Then each is empty
        for path in feeds {
            assert!(feed(&alice, path).await.is_empty(), "{moment}: {path}");
        }

        // When the state is reset to the seed
        let reset = server.admin(Method::POST, "reset", None).await;
        assert!(reset.status.is_success(), "{:?}", reset.body);
    }
}

#[tokio::test]
async fn a_private_event_of_an_sso_org_shows_only_after_the_token_is_sso_authorized() {
    // Given alice opened an issue in the private repository of acme, which then enforces SSO,
    // and alice holds an OAuth user token without an SSO authorization
    let server = start().await;
    act(&server).await;
    let store = &server.server.services().store;
    store
        .update(|tx| {
            let mut org = (**tx.table::<Accounts>().get(fixture::ORG_ID).expect("acme")).clone();
            org.sso_enforced = true;
            tx.table_mut::<Accounts>().replace(org)?;
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: ALICE_OAUTH_TOKEN.into(),
                kind: TokenKind::User,
                user_id: Some(fixture::ALICE_ID),
                app_id: None,
                installation_id: None,
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: vec!["repo".to_owned()],
                expires_at: None,
                revoked: false,
                owner_seeded: true,
                created_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));
    let alice = GoGithub::new(&server).with_token(ALICE_OAUTH_TOKEN);

    // When she reads her feed and the repository's feed
    let before = feed(&alice, "users/alice/events").await;
    let repository = alice.get("repos/acme/private/events").await;
    let network = alice.get("networks/acme/private/events").await;

    // Then none shows the private event: her feed leaves it out, and the repository and its
    // network answer 403 with the SSO header
    assert_eq!(in_repo(&before, "acme/private"), 0);
    assert!(in_repo(&before, "acme/public") > 0);
    for answer in [&repository, &network] {
        assert_eq!(answer.status.as_u16(), 403, "{:?}", answer.body);
        assert!(answer.header("x-github-sso").starts_with("required; url="));
    }

    // When the token is authorized for acme's SSO
    store
        .update(|tx| hubdouble_auth::record_sso(tx, fixture::ALICE_ID, fixture::ORG_ID))
        .unwrap_or_else(|error| panic!("{error}"));

    // Then her feed shows the private event and the network answers
    let after = feed(&alice, "users/alice/events").await;
    assert!(in_repo(&after, "acme/private") > 0);
    let network = alice.get("networks/acme/private/events").await;
    assert_eq!(network.status.as_u16(), 200, "{:?}", network.body);
}

#[tokio::test]
async fn the_events_of_a_repository_made_private_leave_the_public_feeds() {
    // Given alice acted in the public repository, which then becomes private
    let server = start().await;
    act(&server).await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            let mut repo = (**tx
                .table::<Repos>()
                .get(fixture::PUBLIC_REPO_ID)
                .ok_or_else(ApiError::not_found)?)
            .clone();
            repo.visibility = Visibility::Private;
            tx.table_mut::<Repos>().replace(repo)?;
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let anonymous = GoGithub::new(&server);

    // When the public feeds and alice's own feed are read
    let mut public = Vec::new();
    for path in [
        "events",
        "orgs/acme/events",
        "users/alice/events/public",
        "users/alice/events",
    ] {
        public.push((path, feed(&anonymous, path).await));
    }
    let own = feed(&alice, "users/alice/events").await;

    // Then only alice's own feed still shows the repository's events
    for (path, events) in public {
        assert_eq!(in_repo(&events, "acme/public"), 0, "{path}");
    }
    assert!(in_repo(&own, "acme/public") > 0);
}

#[tokio::test]
async fn event_feeds_hold_only_the_past_30_days() {
    // Given events in the public repository
    let server = start().await;
    act(&server).await;
    let anonymous = GoGithub::new(&server);
    let fresh = feed(&anonymous, "repos/acme/public/events").await;

    // When 29 days pass, and then 2 more
    server.clock.advance(29 * DAY);
    let within = feed(&anonymous, "repos/acme/public/events").await;
    server.clock.advance(2 * DAY);
    let past = feed(&anonymous, "repos/acme/public/events").await;

    // Then the events show within 30 days and are gone after
    assert!(fresh.len() >= 4);
    assert_eq!(within, fresh);
    assert_eq!(past, Vec::<Value>::new());
}

#[tokio::test]
async fn a_new_event_drops_the_events_past_30_days_from_the_store() {
    // Given events in the public repository, and 31 days later
    let server = start().await;
    act(&server).await;
    server.clock.advance(31 * DAY);

    // When alice opens another issue
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    ok(
        &alice
            .post("repos/acme/public/issues", &json!({"title": "Later"}))
            .await,
        "issue",
    );

    // Then the store keeps only that issue's event
    let kept: Vec<&'static str> = server
        .server
        .services()
        .store
        .view(|tx| {
            Ok(tx
                .table::<ActivityEvents>()
                .iter()
                .map(|e| e.kind)
                .collect())
        })
        .unwrap_or_else(|error: ApiError| panic!("{error}"));
    assert_eq!(kept, ["IssuesEvent"]);
}

#[tokio::test]
async fn a_network_feed_lists_the_events_of_all_its_repositories_newest_first() {
    // Given bob's public fork of acme/public, and issues opened in turn in each of them
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "repository", "id": 9001, "owner": "bob", "name": "public",
                      "visibility": "public", "fork_of": "acme/public"}),
        )
        .start()
        .await;
    for n in 0..3 {
        for (token, repo) in [
            (fixture::ALICE_TOKEN, "acme/public"),
            (fixture::BOB_TOKEN, "bob/public"),
        ] {
            let client = GoGithub::new(&server).with_token(token);
            let title = format!("{repo} {n}");
            ok(
                &client
                    .post(&format!("repos/{repo}/issues"), &json!({"title": title}))
                    .await,
                "issue",
            );
        }
    }

    // When the network feed is read
    let network = feed(&GoGithub::new(&server), "networks/acme/public/events").await;

    // Then it lists the issues of both repositories, the newest first
    let titles: Vec<&str> = network
        .iter()
        .filter_map(|e| e["payload"]["issue"]["title"].as_str())
        .collect();
    assert_eq!(
        titles,
        [
            "bob/public 2",
            "acme/public 2",
            "bob/public 1",
            "acme/public 1",
            "bob/public 0",
            "acme/public 0"
        ]
    );
}

#[tokio::test]
async fn a_busy_repository_keeps_only_the_events_that_a_feed_can_still_list() {
    // Given one issue of carol in acme/public, then 700 issues of alice there
    let server = start().await;
    let store = &server.server.services().store;
    let open = async |token: &str, title: String| {
        let client = GoGithub::new(&server).with_token(token);
        ok(
            &client
                .post("repos/acme/public/issues", &json!({"title": title}))
                .await,
            "issue",
        );
    };
    open(fixture::CAROL_TOKEN, "carol".to_owned()).await;
    for n in 0..700 {
        open(fixture::ALICE_TOKEN, format!("alice {n}")).await;
    }

    // When the store and the feeds are read
    let titles: Vec<String> = store
        .view(|tx| {
            Ok(tx
                .table::<ActivityEvents>()
                .in_repo(fixture::PUBLIC_REPO_ID)
                .map(|e| {
                    e.payload["issue"]["title"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned()
                })
                .collect())
        })
        .unwrap_or_else(|error: ApiError| panic!("{error}"));
    let anonymous = GoGithub::new(&server);
    let carol = feed(&anonymous, "users/carol/events").await;
    let last_page = feed(&anonymous, "repos/acme/public/events?per_page=100&page=3").await;
    let network_last_page = feed(
        &anonymous,
        "networks/acme/public/events?per_page=100&page=3",
    )
    .await;

    // Then alice's oldest issue, past the 300 newest of every feed it is in, is gone, and
    // carol's issue stays in her feed, while the repository and network feeds still page to
    // 300 events
    assert!(!titles.iter().any(|t| t == "alice 0"));
    assert!(titles.iter().any(|t| t == "carol"));
    assert_eq!(
        carol
            .iter()
            .map(|e| e["payload"]["issue"]["title"].clone())
            .collect::<Vec<_>>(),
        [json!("carol")]
    );
    for page in [&last_page, &network_last_page] {
        assert_eq!(page.len(), 100);
        assert_eq!(
            page.last().map(|e| e["payload"]["issue"]["title"].clone()),
            Some(json!("alice 400"))
        );
    }
}

#[tokio::test]
async fn an_event_past_30_days_is_dropped_behind_a_newer_one_after_the_clock_moved_back() {
    // Given an issue opened 40 days ahead, then the clock moved back and a second issue opened
    let server = start().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let start = server.clock.now();
    let open = async |title: &str| {
        ok(
            &alice
                .post("repos/acme/public/issues", &json!({"title": title}))
                .await,
            "issue",
        );
    };
    server.clock.set(start.plus_seconds(40 * DAY));
    open("Ahead").await;
    server.clock.set(start);
    open("Behind").await;
    server.clock.set(start.plus_seconds(35 * DAY));

    // When alice opens a third issue, when only the second is past 30 days
    open("Later").await;

    // Then the store drops the second issue's event and keeps the other two
    let kept: Vec<String> = server
        .server
        .services()
        .store
        .view(|tx| {
            Ok(tx
                .table::<ActivityEvents>()
                .iter()
                .map(|e| {
                    e.payload["issue"]["title"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned()
                })
                .collect())
        })
        .unwrap_or_else(|error: ApiError| panic!("{error}"));
    assert_eq!(kept, ["Ahead", "Later"]);
}

#[tokio::test]
async fn an_event_past_30_days_is_dropped_behind_many_newer_ones_after_the_clock_moved_back() {
    // Given 100 issues opened 40 days ahead, then the clock moved back and one more issue opened
    let server = start().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let start = server.clock.now();
    let open = async |title: &str| {
        ok(
            &alice
                .post("repos/acme/public/issues", &json!({"title": title}))
                .await,
            "issue",
        );
    };
    server.clock.set(start.plus_seconds(40 * DAY));
    for _ in 0..100 {
        open("Ahead").await;
    }
    server.clock.set(start);
    open("Behind").await;
    server.clock.set(start.plus_seconds(35 * DAY));

    // When alice opens three more issues, when only the one behind is past 30 days
    for _ in 0..3 {
        open("Later").await;
    }

    // Then the store drops the event of the issue behind and keeps the 103 others
    let kept: Vec<String> = server
        .server
        .services()
        .store
        .view(|tx| {
            Ok(tx
                .table::<ActivityEvents>()
                .iter()
                .map(|e| {
                    e.payload["issue"]["title"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned()
                })
                .collect())
        })
        .unwrap_or_else(|error: ApiError| panic!("{error}"));
    assert!(!kept.iter().any(|t| t == "Behind"));
    assert_eq!(kept.len(), 103);
}

#[tokio::test]
async fn a_busy_repository_keeps_an_event_that_outlives_its_newer_ones_after_the_clock_moved_back()
{
    // Given an issue opened 40 days ahead, then the clock moved back and 340 more issues opened
    let server = start().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let start = server.clock.now();
    let open = async |title: String| {
        ok(
            &alice
                .post("repos/acme/public/issues", &json!({"title": title}))
                .await,
            "issue",
        );
    };
    server.clock.set(start.plus_seconds(40 * DAY));
    open("Ahead".to_owned()).await;
    server.clock.set(start);
    for n in 0..340 {
        open(format!("Behind {n}")).await;
    }

    // When the clock is 35 days on, when only the first issue is inside 30 days
    server.clock.set(start.plus_seconds(35 * DAY));
    let events = feed(&GoGithub::new(&server), "repos/acme/public/events").await;

    // Then the repository feed still lists the first issue's event
    assert_eq!(
        events
            .iter()
            .map(|e| e["payload"]["issue"]["title"].clone())
            .collect::<Vec<_>>(),
        [json!("Ahead")]
    );
}
