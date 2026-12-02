#[path = "../../api-reviews/tests/support/conformance.rs"]
#[expect(dead_code, reason = "each test file uses a part of the shared support")]
mod support;

use http::{Method, StatusCode};
use hubdouble_testkit::{GoGithub, fixture};
use serde_json::{Value, json};
use support::{PULL, TOKEN, api_call, check, field_id, fixture_server, head_sha};

const LINE_FIELDS: [&str; 7] = [
    "line",
    "original_line",
    "start_line",
    "original_start_line",
    "side",
    "start_side",
    "subject_type",
];

async fn review_with_two_comments(client: &GoGithub, sha: &str) -> i64 {
    let draft = json!({
        "commit_id": sha, "event": "COMMENT", "body": "Two notes",
        "comments": [
            {"body": "First", "path": "src/feature.txt", "line": 1, "side": "RIGHT"},
            {"body": "Second", "path": "src/feature.txt", "line": 3, "side": "RIGHT"}
        ]
    });
    let review = api_call(
        client,
        Method::POST,
        &format!("{PULL}/reviews"),
        Some(&draft),
        ("pulls/create-review", 200),
    )
    .await;
    field_id(&review, "id")
}

#[tokio::test]
async fn the_comments_of_one_review_list_in_order_without_line_fields() {
    // Given a review with two comments and a single comment that makes its own review
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let sha = head_sha(&server);
    let review = review_with_two_comments(&alice, &sha).await;
    let single = json!({"body": "Alone", "commit_id": sha, "path": "src/feature.txt", "line": 2, "side": "RIGHT"});
    api_call(
        &alice,
        Method::POST,
        &format!("{PULL}/comments"),
        Some(&single),
        ("pulls/create-review-comment", 201),
    )
    .await;
    let path = format!("{PULL}/reviews/{review}/comments");

    // When the review's comments are listed, whole and a page at a time
    let all = check(
        &alice.get(&path).await,
        200,
        "pulls/list-comments-for-review",
    );
    let first = alice.get(&format!("{path}?per_page=1")).await;

    // Then only the review's comments come, oldest first, without the line and subject fields
    let bodies: Vec<&Value> = all.as_array().unwrap().iter().map(|c| &c["body"]).collect();
    assert_eq!(bodies, [&json!("First"), &json!("Second")]);
    for comment in all.as_array().unwrap() {
        assert_eq!(comment["pull_request_review_id"], review);
        assert_eq!(comment["user"]["login"], fixture::ALICE);
        for field in LINE_FIELDS {
            assert!(comment.get(field).is_none(), "{field} in {comment}");
        }
    }
    assert_eq!(
        check(&first, 200, "pulls/list-comments-for-review")[0]["body"],
        "First"
    );
    let link = first.header("link");
    let next = format!(
        "{}repositories/{}/pulls/1/reviews/{review}/comments?per_page=1&page=2",
        alice.base(),
        fixture::PUBLIC_REPO_ID
    );
    assert!(link.contains(&format!("<{next}>; rel=\"next\"")), "{link}");
    let second = alice.get(next.strip_prefix(alice.base()).unwrap()).await;
    assert_eq!(
        check(&second, 200, "pulls/list-comments-for-review")[0]["body"],
        "Second"
    );
}

#[tokio::test]
async fn a_review_lists_comments_only_on_its_pull_request_and_to_who_may_see_it() {
    // Given alice's pending review with a comment
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let draft = json!({
        "commit_id": head_sha(&server),
        "comments": [{"body": "Draft", "path": "src/feature.txt", "line": 1, "side": "RIGHT"}]
    });
    let pending = api_call(
        &alice,
        Method::POST,
        &format!("{PULL}/reviews"),
        Some(&draft),
        ("pulls/create-review", 200),
    )
    .await;
    let id = field_id(&pending, "id");
    let path = format!("{PULL}/reviews/{id}/comments");

    // When alice, bob, and requests through an absent pull request or an absent review list it
    let own = alice.get(&path).await;
    let other = bob.get(&path).await;
    let wrong_pull = alice
        .get(&format!("repos/acme/public/pulls/2/reviews/{id}/comments"))
        .await;
    let absent = alice.get(&format!("{PULL}/reviews/1/comments")).await;

    // Then only alice sees the draft comment, and the others answer 404
    assert_eq!(
        check(&own, 200, "pulls/list-comments-for-review")[0]["body"],
        "Draft"
    );
    for answer in [&other, &wrong_pull, &absent] {
        check(answer, 404, "pulls/list-comments-for-review");
    }
}

#[tokio::test]
async fn a_review_with_no_comments_lists_an_empty_array() {
    // Given an approval without comments
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let approval = api_call(
        &alice,
        Method::POST,
        &format!("{PULL}/reviews"),
        Some(&json!({"event": "APPROVE"})),
        ("pulls/create-review", 200),
    )
    .await;
    let id = field_id(&approval, "id");

    // When its comments are listed
    let answer = alice.get(&format!("{PULL}/reviews/{id}/comments")).await;

    // Then the list is empty and has no Link header
    assert_eq!(
        check(&answer, 200, "pulls/list-comments-for-review"),
        json!([])
    );
    assert!(answer.headers.get("link").is_none());
}

#[tokio::test]
async fn the_operations_hide_an_unseen_repository_and_ask_for_pull_requests_permission() {
    // Given an installation token with metadata read only
    let server = fixture_server().await;
    let client = GoGithub::new(&server).with_token(TOKEN);

    for (method, route) in [
        (Method::GET, "1/reviews/8/comments"),
    ] {
        // When it calls each operation on the public and on the private repository
        let denied = client
            .call(method.clone(), &format!("repos/acme/public/pulls/{route}"))
            .await;
        let unseen = client
            .call(method.clone(), &format!("repos/acme/private/pulls/{route}"))
            .await;

        // Then the public one asks for pull_requests and the private one does not exist
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{method} {route}");
        assert!(
            denied
                .header("x-accepted-github-permissions")
                .starts_with("pull_requests="),
            "{method} {route}"
        );
        assert_eq!(unseen.status, StatusCode::NOT_FOUND, "{method} {route}");
    }
}
