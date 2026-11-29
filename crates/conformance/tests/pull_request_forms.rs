use http::{Method, StatusCode};
use hubdouble_testkit::fixture::{self, ALICE_TOKEN, BOB_TOKEN};
use hubdouble_testkit::{Delivery, GoGithub, TestServer, validate};
use serde_json::{Value, json};

const REPO: &str = "repos/acme/public";

async fn server() -> TestServer {
    server_with(Vec::new()).await
}

async fn server_with(extra: Vec<Value>) -> TestServer {
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for entry in extra {
        builder = builder.entry(entry);
    }
    for mut entry in fixture::seed() {
        if entry["kind"] == "repository" && entry["name"] == fixture::PUBLIC_REPO {
            entry["collaborators"] = json!([{"login": "bob", "permission": "write"}]);
            if let Some(commits) = entry["commits"].as_array_mut() {
                commits.push(json!({"branch": "feature", "message": "extend the feature",
                    "files": {"src/feature.txt": "feature\nmore\n", "docs/feature.md": "# feature\n"}}));
            }
        }
        if entry["kind"] == "app" {
            entry["events"] = json!(["issues", "pull_request", "pull_request_review"]);
        }
        builder = builder.entry(entry);
    }
    builder
        .entry(json!({"kind": "team", "org": "acme", "name": "Reviewers",
            "privacy": "closed", "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/public", "permission": "write"}]}))
        .entry(json!({"kind": "team", "org": "acme", "name": "Core",
            "parent": "reviewers", "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/public", "permission": "write"}]}))
        .start()
        .await
}

fn alice(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(ALICE_TOKEN)
}

fn bob(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(BOB_TOKEN)
}

async fn webhook(server: &TestServer, event: &str, action: &str) -> Value {
    let deliveries = server.deliveries_in_queue_order().await;
    let found = deliveries
        .iter()
        .find(|d| d.header("x-github-event") == event && d.json()["action"] == action)
        .unwrap_or_else(|| panic!("no {event}.{action} delivery"));
    let payload = found.json();
    if let Err(errors) = validate::webhook_payload(event, Some(action), &payload) {
        panic!("{event}.{action} breaks octokit's schema: {errors:?}");
    }
    payload
}

async fn label_and_assign(client: &GoGithub, number: i64) {
    call(
        client,
        Method::POST,
        &format!("{REPO}/labels"),
        &json!({"name": "bug", "color": "d73a4a"}),
    )
    .await;
    call(
        client,
        Method::PATCH,
        &format!("{REPO}/issues/{number}"),
        &json!({"labels": ["bug"], "assignees": ["alice"]}),
    )
    .await;
}

fn assert_labeled_and_assigned(pull: &Value, what: &str) {
    assert_eq!(pull["labels"][0]["name"], "bug", "{what}");
    assert_eq!(pull["assignees"][0]["login"], "alice", "{what}");
    assert_eq!(pull["assignee"]["login"], "alice", "{what}");
}

async fn comment_review(client: &GoGithub, number: i64, event: Option<&str>) {
    let mut review = json!({"body": "a review", "comments": [
        {"path": "src/feature.txt", "line": 1, "side": "RIGHT", "body": "a line"}
    ]});
    if let Some(event) = event {
        review["event"] = json!(event);
    }
    call(
        client,
        Method::POST,
        &format!("{REPO}/pulls/{number}/reviews"),
        &review,
    )
    .await;
}

async fn call(client: &GoGithub, method: Method, path: &str, body: &Value) -> Value {
    let answer = client.call_json(method, path, body).await;
    assert!(answer.status.is_success(), "{path}: {}", answer.json());
    answer.json()
}

async fn get(client: &GoGithub, path: &str) -> Value {
    let answer = client.get(path).await;
    assert_eq!(answer.status, StatusCode::OK, "{path}: {}", answer.json());
    answer.json()
}

async fn open(client: &GoGithub) -> i64 {
    let opened = call(
        client,
        Method::POST,
        &format!("{REPO}/pulls"),
        &json!({"title": "feature", "head": "feature", "base": "main"}),
    )
    .await;
    opened["number"].as_i64().unwrap_or_default()
}

async fn request_teams(client: &GoGithub, number: i64) {
    call(
        client,
        Method::POST,
        &format!("{REPO}/pulls/{number}/requested_reviewers"),
        &json!({"team_reviewers": ["reviewers", "core"]}),
    )
    .await;
}

fn team<'a>(teams: &'a Value, slug: &str) -> &'a Value {
    teams
        .as_array()
        .and_then(|teams| teams.iter().find(|t| t["slug"] == slug))
        .unwrap_or_else(|| panic!("no team {slug} in {teams}"))
}

#[tokio::test]
async fn a_list_entry_gives_each_requested_team_its_parent_and_the_pull_request_does_not() {
    // Given an open pull request with reviews requested from a team and its child team
    let server = server().await;
    let alice = alice(&server);
    let number = open(&alice).await;
    request_teams(&alice, number).await;
    // When alice lists the pull requests and reads the one pull request
    let listed = get(&alice, &format!("{REPO}/pulls")).await;
    let read = get(&alice, &format!("{REPO}/pulls/{number}")).await;
    // Then a list entry has the parent of each team, null for a team without one
    let teams = &listed[0]["requested_teams"];
    assert_eq!(team(teams, "reviewers")["parent"], Value::Null);
    let parent = &team(teams, "core")["parent"];
    assert_eq!(parent["slug"], "reviewers");
    assert!(parent.get("parent").is_none(), "{parent}");
    // And the pull request has no parent on its requested teams
    for slug in ["reviewers", "core"] {
        let requested = team(&read["requested_teams"], slug);
        assert!(requested.get("parent").is_none(), "{requested}");
    }
}

#[tokio::test]
async fn a_review_request_answer_and_a_review_webhook_keep_the_labels_and_assignees() {
    // Given an open pull request with a label and an assignee
    let server = server().await;
    let alice = alice(&server);
    let number = open(&alice).await;
    label_and_assign(&alice, number).await;
    let reviewers = format!("{REPO}/pulls/{number}/requested_reviewers");
    let request = json!({"reviewers": ["bob"]});
    // When alice requests a review from bob and removes the request
    let requested = call(&alice, Method::POST, &reviewers, &request).await;
    let removed = call(&alice, Method::DELETE, &reviewers, &request).await;
    // And bob reviews it
    call(
        &bob(&server),
        Method::POST,
        &format!("{REPO}/pulls/{number}/reviews"),
        &json!({"event": "COMMENT", "body": "a review"}),
    )
    .await;
    // Then both answers and the review webhook have the label and the assignee
    assert_labeled_and_assigned(&requested, "request");
    assert_labeled_and_assigned(&removed, "removal");
    let submitted = webhook(&server, "pull_request_review", "submitted").await;
    assert_labeled_and_assigned(&submitted["pull_request"], "webhook");
}

#[tokio::test]
async fn a_label_webhook_from_an_issue_route_counts_the_changes_as_the_pull_request_does() {
    // Given an open pull request whose head is two commits ahead
    let server = server().await;
    let alice = alice(&server);
    let number = open(&alice).await;
    // When alice labels it through the issue route and reads it
    call(
        &alice,
        Method::POST,
        &format!("{REPO}/issues/{number}/labels"),
        &json!(["bug"]),
    )
    .await;
    let read = get(&alice, &format!("{REPO}/pulls/{number}")).await;
    // Then the webhook counts the commits, lines and files as the pull request does
    let labeled = webhook(&server, "pull_request", "labeled").await;
    assert_eq!(read["commits"], 2);
    assert_eq!(read["changed_files"], 2);
    for field in ["commits", "additions", "deletions", "changed_files"] {
        assert_eq!(labeled["pull_request"][field], read[field], "{field}");
    }
}

#[tokio::test]
async fn a_label_webhook_from_an_issue_route_gives_requested_teams_in_the_webhook_form() {
    // Given an open pull request with reviews requested from a team and its child team
    let server = server().await;
    let alice = alice(&server);
    let number = open(&alice).await;
    request_teams(&alice, number).await;
    // When alice labels it through the issue route
    call(
        &alice,
        Method::POST,
        &format!("{REPO}/issues/{number}/labels"),
        &json!(["bug"]),
    )
    .await;
    // Then the webhook matches octokit's schema and names both teams
    let labeled = webhook(&server, "pull_request", "labeled").await;
    let teams = &labeled["pull_request"]["requested_teams"];
    for slug in ["reviewers", "core"] {
        assert_eq!(team(teams, slug)["slug"], slug);
    }
}

#[tokio::test]
async fn a_review_webhook_gives_a_requested_child_team_its_parent_in_the_webhook_form() {
    // Given an open pull request with reviews requested from a team and its child team
    let server = server().await;
    let alice = alice(&server);
    let number = open(&alice).await;
    request_teams(&alice, number).await;
    // When bob reviews it
    call(
        &bob(&server),
        Method::POST,
        &format!("{REPO}/pulls/{number}/reviews"),
        &json!({"event": "COMMENT", "body": "a review"}),
    )
    .await;
    // Then the webhook matches octokit's schema and names the child team's parent
    let submitted = webhook(&server, "pull_request_review", "submitted").await;
    let teams = &submitted["pull_request"]["requested_teams"];
    assert_eq!(team(teams, "core")["parent"]["slug"], "reviewers");
}

#[tokio::test]
async fn each_webhook_of_one_issue_route_write_carries_the_pull_request_after_the_write() {
    // Given an open pull request
    let server = server().await;
    let alice = alice(&server);
    let number = open(&alice).await;
    // When alice renames and closes it, adds two labels and assigns herself in one write
    call(
        &alice,
        Method::PATCH,
        &format!("{REPO}/issues/{number}"),
        &json!({"title": "renamed", "state": "closed", "labels": ["bug", "docs"],
                "assignees": ["alice"]}),
    )
    .await;
    // Then each webhook of the write carries the pull request as it is after the write
    let deliveries = server.deliveries_in_queue_order().await;
    let actions: Vec<Value> = deliveries
        .iter()
        .map(Delivery::json)
        .filter(|p| p["action"] != "opened")
        .collect();
    let names: Vec<&str> = actions
        .iter()
        .filter_map(|p| p["action"].as_str())
        .collect();
    assert_eq!(
        names,
        ["edited", "closed", "labeled", "labeled", "assigned"]
    );
    for payload in &actions {
        let pull = &payload["pull_request"];
        assert_eq!(payload["number"], number);
        assert_eq!(pull["number"], number);
        assert_eq!(pull["title"], "renamed");
        assert_eq!(pull["state"], "closed");
        assert_eq!(pull["labels"].as_array().map(Vec::len), Some(2));
        assert_eq!(pull["assignee"]["login"], "alice");
        assert_eq!(pull["commits"], 2);
    }
}

#[tokio::test]
async fn each_webhook_of_one_review_request_write_carries_every_requested_reviewer() {
    // Given an open pull request
    let server = server().await;
    let alice = alice(&server);
    let number = open(&alice).await;
    // When alice requests reviews from bob and two teams in one write
    call(
        &alice,
        Method::POST,
        &format!("{REPO}/pulls/{number}/requested_reviewers"),
        &json!({"reviewers": ["bob"], "team_reviewers": ["reviewers", "core"]}),
    )
    .await;
    // Then each review_requested webhook carries the pull request after the write
    let deliveries = server.deliveries_in_queue_order().await;
    let requested: Vec<Value> = deliveries
        .iter()
        .map(Delivery::json)
        .filter(|p| p["action"] == "review_requested")
        .collect();
    assert_eq!(requested.len(), 3);
    for payload in &requested {
        let pull = &payload["pull_request"];
        assert_eq!(pull["number"], number);
        assert_eq!(pull["requested_reviewers"][0]["login"], "bob");
        assert_eq!(pull["requested_teams"].as_array().map(Vec::len), Some(2));
    }
}

#[tokio::test]
async fn a_review_edit_after_the_head_fork_is_deleted_sends_a_null_head_repo() {
    // Given a pull request from bob's fork with a review of bob
    let server = server_with(vec![json!({
        "kind": "repository", "id": 3201, "owner": "bob", "name": "public",
        "fork_of": "acme/public",
        "commits": [{"branch": "fork-work", "message": "fork change", "files": {"a.txt": "a\n"}}]
    })])
    .await;
    let alice = alice(&server);
    let bob = bob(&server);
    let opened = call(
        &alice,
        Method::POST,
        &format!("{REPO}/pulls"),
        &json!({"title": "Fork work", "head": "bob:fork-work", "base": "main"}),
    )
    .await;
    let reviews = format!("{REPO}/pulls/{}/reviews", opened["number"]);
    let review = call(
        &bob,
        Method::POST,
        &reviews,
        &json!({"event": "COMMENT", "body": "a review"}),
    )
    .await;
    // When bob deletes his fork and edits the review
    let deleted = server.admin(Method::DELETE, "repos/bob/public", None).await;
    assert!(deleted.status.is_success(), "{:?}", deleted.body);
    call(
        &bob,
        Method::PUT,
        &format!("{reviews}/{}", review["id"]),
        &json!({"body": "an edited review"}),
    )
    .await;
    // Then the edited webhook matches octokit's schema with no head repository
    let edited = webhook(&server, "pull_request_review", "edited").await;
    assert_eq!(edited["pull_request"]["head"]["repo"], Value::Null);
    // And the review's events in the feed match the pinned schema with no head repository
    let feed = get(&alice, &format!("{REPO}/events")).await;
    if let Err(errors) = validate::openapi_response("activity/list-repo-events", 200, &feed) {
        panic!("the repository events break the pinned schema: {errors:?}");
    }
    let updated = feed
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| e["type"] == "PullRequestReviewEvent" && e["payload"]["action"] == "updated")
        .unwrap_or_else(|| panic!("no updated review event in {feed}"));
    assert_eq!(
        updated["payload"]["pull_request"]["head"]["repo"],
        Value::Null
    );
}

#[tokio::test]
async fn a_label_added_with_a_reopen_carries_the_merge_state_after_the_reopen() {
    // Given a closed pull request in a repository that computes mergeability at once
    let server = server_with(vec![
        json!({"kind": "mergeability", "repository": "acme/public", "reads": 0}),
    ])
    .await;
    let alice = alice(&server);
    let number = open(&alice).await;
    call(
        &alice,
        Method::POST,
        &format!("{REPO}/labels"),
        &json!({"name": "bug", "color": "d73a4a"}),
    )
    .await;
    let issue = format!("{REPO}/issues/{number}");
    call(&alice, Method::PATCH, &issue, &json!({"state": "closed"})).await;
    // When one issue edit renames it, reopens it and adds a label
    call(
        &alice,
        Method::PATCH,
        &issue,
        &json!({"title": "Reopened feature", "state": "open", "labels": ["bug"]}),
    )
    .await;
    // Then the labeled webhook has the merge state that the reopen computed
    let labeled = webhook(&server, "pull_request", "labeled").await;
    let read = get(&alice, &format!("{REPO}/pulls/{number}")).await;
    assert_eq!(read["mergeable"], json!(true));
    assert_eq!(labeled["pull_request"]["mergeable"], read["mergeable"]);
    assert_eq!(
        labeled["pull_request"]["mergeable_state"],
        read["mergeable_state"]
    );
    assert_eq!(
        labeled["pull_request"]["merge_commit_sha"],
        read["merge_commit_sha"]
    );
}

#[tokio::test]
async fn a_pending_review_comment_does_not_count_in_review_comments() {
    // Given an open pull request with a published review comment of alice
    let server = server().await;
    let alice = alice(&server);
    let number = open(&alice).await;
    comment_review(&alice, number, Some("COMMENT")).await;
    // When bob starts a review with a comment and does not submit it
    comment_review(&bob(&server), number, None).await;
    // Then the pull request counts only the published comment, for alice and for bob
    for client in [&alice, &bob(&server)] {
        let read = get(client, &format!("{REPO}/pulls/{number}")).await;
        assert_eq!(read["review_comments"], 1);
    }
}
