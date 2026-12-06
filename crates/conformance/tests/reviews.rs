#[path = "../../api-reviews/tests/support/conformance.rs"]
mod support;

use http::{Method, StatusCode};
use hubdouble_testkit::{GoGithub, Graphql, fixture};
use serde_json::{Value, json};
use support::{
    COMMENTS, PULL, PULLS_WRITE_TOKEN, TOKEN, api_call, assert_reactions, check, drain, field_id,
    fixture_server, graphql, head_sha, reset_feature, update_feature, webhook,
};

macro_rules! rest {
    ($client:expr, $method:ident, $path:expr, $op:literal, $status:literal) => {
        api_call(&$client, Method::$method, &$path, None, ($op, $status)).await
    };
    ($client:expr, $method:ident, $path:expr, $op:literal, $status:literal, $body:expr) => {
        api_call(
            &$client,
            Method::$method,
            &$path,
            Some(&$body),
            ($op, $status),
        )
        .await
    };
}

macro_rules! doc {
    ($name:literal) => {
        include_str!(concat!(
            "../../../docs/inventory/graphql/",
            $name,
            ".graphql"
        ))
    };
}

#[tokio::test]
async fn pending_reviews_publish_file_and_line_comments_with_the_review() {
    let server = fixture_server().await;
    let client = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let api = Graphql::new(client.clone());
    let list = format!("{PULL}/reviews");
    let draft = json!({
        "body": "Private", "commit_id": head_sha(&server), "comments": [
            {"body": "Line", "path": "src/feature.txt", "line": 3, "side": "RIGHT", "start_line": 1, "start_side": "RIGHT"}
        ]
    });
    let review = rest!(client, POST, list, "pulls/create-review", 200, draft);
    let id = field_id(&review, "id");
    let path = format!("{list}/{id}");
    assert_eq!(review["state"], "PENDING");
    assert!(review.get("submitted_at").is_none());
    assert_eq!(rest!(client, GET, path, "pulls/get-review", 200)["id"], id);
    assert_eq!(
        rest!(GoGithub::new(&server), GET, list, "pulls/list-reviews", 200),
        json!([])
    );
    assert_eq!(client.post(&list, &json!({})).await.status.as_u16(), 422);
    let thread = graphql(
        &api,
        doc!("fileThread"),
        &json!({
            "review": review["node_id"], "path": "src/feature.txt", "body": "File",
        }),
    )
    .await["addPullRequestReviewThread"]["thread"]["id"]
        .clone();
    assert!(drain(&server).await.is_empty());

    let submit_path = format!("{path}/events");
    let submit = json!({"event": "REQUEST_CHANGES", "body": "Make this change"});
    let result = rest!(
        client,
        POST,
        submit_path,
        "pulls/submit-review",
        200,
        submit
    );
    assert_eq!(result["state"], "CHANGES_REQUESTED");
    assert_eq!(result["submitted_at"], "2026-01-01T00:00:00Z");
    assert_eq!(result["commit_id"], review["commit_id"]);
    assert_eq!(
        client.call(Method::DELETE, &path).await.status.as_u16(),
        422
    );
    assert_eq!(
        client.post(&submit_path, &submit).await.status.as_u16(),
        422
    );

    let comments = rest!(
        client,
        GET,
        format!("{PULL}/comments"),
        "pulls/list-review-comments",
        200
    );
    assert_eq!(comments[0]["line"], 3);
    assert_eq!(comments[0]["start_line"], 1);
    assert_eq!(comments[1]["subject_type"], "file");
    for field in ["line", "original_line", "position", "original_position"] {
        assert_eq!(comments[1][field], 1, "{field}");
    }
    assert_eq!(comments[1]["diff_hunk"], "");
    assert_eq!(comments[1]["side"], "RIGHT");
    assert!(comments[1]["start_line"].is_null());
    assert_eq!(comments[1]["pull_request_review_id"], id);

    let vars = json!({"thread": thread});
    let resolved = graphql(&api, doc!("resolveThread"), &vars).await;
    assert_eq!(
        resolved["resolveReviewThread"]["thread"]["isResolved"],
        true
    );
    let undo = "mutation($thread:ID!){unresolveReviewThread(input:{threadId:$thread}){thread{id isResolved}}}";
    assert_eq!(
        graphql(&api, undo, &vars).await["unresolveReviewThread"]["thread"]["isResolved"],
        false
    );
    let deliveries = drain(&server).await;
    assert_eq!(deliveries.len(), 5);
    assert_eq!(
        webhook(&deliveries, "pull_request_review", "submitted")["review"]["id"],
        id
    );
    let resolved = webhook(&deliveries, "pull_request_review_thread", "resolved");
    assert_eq!(
        resolved["thread"]["comments"][0]["pull_request_review_id"],
        id
    );
    assert_eq!(
        webhook(&deliveries, "pull_request_review_thread", "unresolved")["thread"]["node_id"],
        thread
    );
}

#[tokio::test]
async fn go_github_can_reply_through_the_review_comment_collection() {
    let server = fixture_server().await;
    let client = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let path = format!("{PULL}/comments");
    let root = rest!(
        client,
        POST,
        path,
        "pulls/create-review-comment",
        201,
        json!({"body": "Root", "path": "src/feature.txt", "line": 1, "commit_id": head_sha(&server)})
    );
    let parent = field_id(&root, "id");
    let reply = rest!(
        client,
        POST,
        path,
        "pulls/create-review-comment",
        201,
        json!({"body": "Reply", "in_reply_to": parent})
    );
    assert_eq!(reply["in_reply_to_id"], parent);
    assert_eq!(reply["body"], "Reply");
}

#[tokio::test]
async fn a_review_and_its_comments_take_bodies_of_at_most_65536_characters() {
    // Given a body of 65536 two-byte characters and one of a character more, which GitHub
    // refuses with a 422 for a review and its comments, as client logs of a review show
    let server = fixture_server().await;
    let client = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let api = Graphql::new(client.clone());
    let at_limit = "é".repeat(65_536);
    let over = format!("{at_limit}x");
    let reviews = format!("{PULL}/reviews");
    let comments = format!("{PULL}/comments");
    let sha = head_sha(&server);
    let on_line =
        |body: &str| json!({"body": body, "path": "src/feature.txt", "line": 1, "commit_id": sha});

    // When alice writes reviews, review comments and a thread with each body, and an admin
    // seeds a review with the longer one
    let root = rest!(
        client,
        POST,
        comments,
        "pulls/create-review-comment",
        201,
        on_line(&at_limit)
    );
    let id = field_id(&root, "id");
    let mut refused = vec![
        client.post(&comments, &on_line(&over)).await,
        client
            .post(&format!("{comments}/{id}/replies"), &json!({"body": over}))
            .await,
        client
            .call_json(
                Method::PATCH,
                &format!("{COMMENTS}/{id}"),
                &json!({"body": over}),
            )
            .await,
        client.post(&reviews, &json!({"body": over})).await,
        client
            .post(&reviews, &json!({"comments": [on_line(&over)]}))
            .await,
    ];
    let pending = rest!(
        client,
        POST,
        reviews,
        "pulls/create-review",
        200,
        json!({"body": at_limit})
    );
    let review = format!("{reviews}/{}", field_id(&pending, "id"));
    refused.push(
        client
            .call_json(Method::PUT, &review, &json!({"body": over}))
            .await,
    );
    refused.push(
        client
            .post(
                &format!("{review}/events"),
                &json!({"event": "COMMENT", "body": over}),
            )
            .await,
    );
    let thread = api
        .query(
            doc!("fileThread"),
            &json!({"review": pending["node_id"], "path": "src/feature.txt", "body": over}),
        )
        .await
        .json();
    let seeded = server
        .admin(
            Method::POST,
            "review",
            Some(&json!({"repository": "acme/public", "pull_number": 1,
                "author": fixture::BOB, "body": over})),
        )
        .await;

    // Then the bodies at the limit stay and each longer one is refused
    assert_eq!(root["body"], json!(at_limit));
    assert_eq!(pending["body"], json!(at_limit));
    for answer in &refused {
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert!(thread["data"]["addPullRequestReviewThread"].is_null());
    assert_eq!(thread["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(seeded.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn review_comments_replies_and_reactions_share_the_same_records() {
    let server = fixture_server().await;
    let client = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let path = format!("{PULL}/comments");
    let body = json!({"body": "Root", "path": "src/feature.txt", "line": 1, "commit_id": head_sha(&server)});
    let root = rest!(client, POST, path, "pulls/create-review-comment", 201, body);
    let id = field_id(&root, "id");
    let comment = format!("{COMMENTS}/{id}");
    let reply_path = format!("{path}/{id}/replies");
    server.clock.advance(2);
    let reply = rest!(
        client,
        POST,
        reply_path,
        "pulls/create-reply-for-review-comment",
        201,
        json!({"body": "Reply"})
    );
    assert_eq!(reply["in_reply_to_id"], id);
    let repo = format!(
        "{COMMENTS}?sort=updated&direction=desc&since=2026-01-01T00%3A00%3A00Z&per_page=1&page=1"
    );
    assert_eq!(
        rest!(
            client,
            GET,
            repo,
            "pulls/list-review-comments-for-repo",
            200
        ),
        json!([reply])
    );
    let first = client.get(&format!("{path}?per_page=1&page=1")).await;
    assert!(first.header("link").contains("page=2>; rel=\"next\""));
    assert_eq!(
        check(&first, 200, "pulls/list-review-comments")[0]["id"],
        id
    );
    let second = format!("{path}?per_page=1&page=2");
    assert_eq!(
        rest!(client, GET, second, "pulls/list-review-comments", 200)[0]["id"],
        reply["id"]
    );

    assert_reactions(&client, &comment).await;

    let edited = rest!(
        client,
        PATCH,
        comment,
        "pulls/update-review-comment",
        200,
        json!({"body": "Edited"})
    );
    assert_eq!(edited["body"], "Edited");
    assert_eq!(
        client.call(Method::DELETE, &comment).await.status.as_u16(),
        204
    );
    assert_eq!(client.get(&comment).await.status.as_u16(), 404);
    let deliveries = drain(&server).await;
    for action in ["created", "edited", "deleted"] {
        assert_eq!(
            webhook(&deliveries, "pull_request_review_comment", action)["comment"]["id"],
            id
        );
    }
}

#[tokio::test]
async fn another_users_review_comment_changes_only_with_push_access() {
    // Given review comments by bob, a reader of acme/public
    let server = fixture_server().await;
    let as_bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let path = format!("{PULL}/comments");
    let mut comments = Vec::new();
    for body in ["First", "Second"] {
        let draft = json!({"body": body, "path": "src/feature.txt", "line": 1, "commit_id": head_sha(&server)});
        let created = rest!(
            as_bob,
            POST,
            path,
            "pulls/create-review-comment",
            201,
            draft
        );
        comments.push(format!("{COMMENTS}/{}", field_id(&created, "id")));
    }
    let as_carol = GoGithub::new(&server).with_token(fixture::CAROL_TOKEN);
    let as_alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let as_installation = GoGithub::new(&server).with_token(PULLS_WRITE_TOKEN);
    let edit = json!({"body": "Edited"});

    // When carol, who has no push access, edits and deletes one
    let carol_edit = as_carol.call_json(Method::PATCH, &comments[0], &edit).await;
    let carol_delete = as_carol.call(Method::DELETE, &comments[0]).await;

    // Then both are refused and the comment is unchanged
    for refused in [&carol_edit, &carol_delete] {
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(refused.json()["status"], "403");
    }
    let kept = rest!(as_bob, GET, comments[0], "pulls/get-review-comment", 200);
    assert_eq!(kept["body"], "First");

    // When alice, an org owner, edits it and an installation with pull_requests write deletes the other
    let edited = rest!(
        as_alice,
        PATCH,
        comments[0],
        "pulls/update-review-comment",
        200,
        edit
    );
    let deleted = as_installation.call(Method::DELETE, &comments[1]).await;

    // Then both changes apply
    assert_eq!(edited["body"], "Edited");
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(as_bob.get(&comments[1]).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn reviews_can_be_discarded_edited_or_dismissed_in_the_right_state() {
    let server = fixture_server().await;
    let client = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let list = format!("{PULL}/reviews");
    let draft = json!({"comments": [{"path": "src/feature.txt", "line": 1, "body": "Discard"}]});
    let pending = rest!(client, POST, list, "pulls/create-review", 200, draft);
    let pending = format!("{list}/{}", pending["id"]);
    assert_eq!(
        rest!(client, DELETE, pending, "pulls/delete-pending-review", 200)["state"],
        "PENDING"
    );
    assert_eq!(client.get(&pending).await.status.as_u16(), 404);
    assert_eq!(
        rest!(
            client,
            GET,
            format!("{PULL}/comments"),
            "pulls/list-review-comments",
            200
        ),
        json!([])
    );
    let review = rest!(
        client,
        POST,
        list,
        "pulls/create-review",
        200,
        json!({"event": "APPROVE"})
    );
    let path = format!("{list}/{}", review["id"]);
    let edited = rest!(
        client,
        PUT,
        path,
        "pulls/update-review",
        200,
        json!({"body": "Approved"})
    );
    assert_eq!(edited["body"], "Approved");
    let action = format!("{path}/dismissals");
    let dismissed = rest!(
        client,
        PUT,
        action,
        "pulls/dismiss-review",
        200,
        json!({"message": "Replaced"})
    );
    assert_eq!(dismissed["state"], "DISMISSED");
    rest!(client, PUT, path, "pulls/update-review", 422, json!({}));
    rest!(
        client,
        PUT,
        action,
        "pulls/dismiss-review",
        422,
        json!({"message": "Again"})
    );
    let deliveries = drain(&server).await;
    assert_eq!(
        webhook(&deliveries, "pull_request_review", "edited")["changes"]["body"]["from"],
        ""
    );
    assert_eq!(
        webhook(&deliveries, "pull_request_review", "dismissed")["review"]["id"],
        review["id"]
    );
}

#[tokio::test]
async fn requested_reviewers_page_and_support_team_only_removal() {
    let server = fixture_server().await;
    let client = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let path = format!("{PULL}/requested_reviewers");
    let request = json!({"reviewers": ["alice"], "team_reviewers": ["review-team"]});
    let added = rest!(client, POST, path, "pulls/request-reviewers", 201, request);
    assert_eq!(added["requested_reviewers"][0]["login"], "alice");
    assert_eq!(added["requested_teams"][0]["slug"], "review-team");
    for field in [
        "merged",
        "mergeable",
        "comments",
        "commits",
        "changed_files",
    ] {
        assert!(added.get(field).is_none(), "{field} in pull-request-simple");
    }
    let first = client.get(&format!("{path}?per_page=1&page=1")).await;
    assert!(first.header("link").contains("rel=\"next\""));
    assert_eq!(
        check(&first, 200, "pulls/list-requested-reviewers")["teams"],
        json!([])
    );
    let second = format!("{path}?per_page=1&page=2");
    assert_eq!(
        rest!(client, GET, second, "pulls/list-requested-reviewers", 200)["teams"][0]["slug"],
        "review-team"
    );
    let missing = json!({"team_reviewers": ["review-team"]});
    assert_eq!(
        client
            .call_json(Method::DELETE, &path, &missing)
            .await
            .status
            .as_u16(),
        422
    );
    let remove = json!({"reviewers": [], "team_reviewers": ["review-team"]});
    let removed = rest!(
        client,
        DELETE,
        path,
        "pulls/remove-requested-reviewers",
        200,
        remove
    );
    assert_eq!(removed["requested_teams"], json!([]));
    assert_eq!(removed["requested_reviewers"][0]["login"], "alice");
    let review = json!({"event": "APPROVE"});
    rest!(
        client,
        POST,
        format!("{PULL}/reviews"),
        "pulls/create-review",
        200,
        review
    );
    assert_eq!(
        rest!(client, GET, path, "pulls/list-requested-reviewers", 200),
        json!({"users": [], "teams": []})
    );
    let deliveries = drain(&server).await;
    assert_eq!(
        webhook(&deliveries, "pull_request", "review_requested")["requested_reviewer"]["login"],
        "alice"
    );
    assert_eq!(
        webhook(&deliveries, "pull_request", "review_request_removed")["requested_team"]["slug"],
        "review-team"
    );
}

#[tokio::test]
async fn review_operations_apply_repository_visibility_before_permissions() {
    let server = fixture_server().await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    for (method, route) in [
        (Method::GET, "1/reviews"),
        (Method::POST, "1/reviews"),
        (Method::GET, "1/reviews/8"),
        (Method::DELETE, "1/reviews/8"),
        (Method::POST, "1/reviews/8/events"),
        (Method::PUT, "1/reviews/8"),
        (Method::PUT, "1/reviews/8/dismissals"),
        (Method::GET, "comments"),
        (Method::GET, "comments/8"),
        (Method::PATCH, "comments/8"),
        (Method::DELETE, "comments/8"),
        (Method::GET, "1/comments"),
        (Method::POST, "1/comments"),
        (Method::POST, "1/comments/8/replies"),
        (Method::GET, "comments/8/reactions"),
        (Method::POST, "comments/8/reactions"),
        (Method::GET, "1/requested_reviewers"),
        (Method::POST, "1/requested_reviewers"),
        (Method::DELETE, "1/requested_reviewers"),
    ] {
        let denied = client
            .call(method.clone(), &format!("repos/acme/public/pulls/{route}"))
            .await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{method} {route}");
        assert!(
            denied
                .header("x-accepted-github-permissions")
                .starts_with("pull_requests=")
        );
        let unseen = client
            .call(method.clone(), &format!("repos/acme/private/pulls/{route}"))
            .await;
        assert_eq!(unseen.status, StatusCode::NOT_FOUND, "{method} {route}");
    }
}

#[tokio::test]
async fn inventory_queries_return_reviews_threads_comments_and_cursors() {
    let server = fixture_server().await;
    let client = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let api = Graphql::new(client.clone());
    let add = json!({"event": "COMMENT", "body": "Review body", "comments": [
        {"path": "src/feature.txt", "line": 1, "body": "Thread opening"},
        {"path": "src/feature.txt", "subject_type": "file", "body": "File opening"}
    ]});
    let review = rest!(
        client,
        POST,
        format!("{PULL}/reviews"),
        "pulls/create-review",
        200,
        add
    );
    let vars = json!({"owner": "acme", "name": "public", "repo": "public", "number": 1, "first": 1, "recent": 1});
    let data = graphql(&api, doc!("threadOpenings"), &vars).await;
    let first = &data["repository"]["pullRequest"]["reviewThreads"]["nodes"][0];
    let thread = &first["id"];
    let comment = &first["comments"]["nodes"][0];
    assert_eq!(comment["originalCommit"]["oid"], review["commit_id"]);
    assert_eq!(comment["body"], "Thread opening");
    assert_eq!(first["line"], 1);
    let discussion = graphql(
        &api,
        doc!("implementThreadComments"),
        &json!({"thread": thread}),
    )
    .await;
    let opening = &discussion["node"]["comments"]["nodes"][0];
    assert_eq!(opening["pullRequestReview"]["databaseId"], review["id"]);
    let reply_path = format!("{PULL}/comments/{}/replies", opening["databaseId"]);
    let reply = rest!(
        client,
        POST,
        reply_path,
        "pulls/create-reply-for-review-comment",
        201,
        json!({"body": "Reply"})
    );
    let node = graphql(
        &api,
        doc!("originalCommentEdit"),
        &json!({"id": reply["node_id"]}),
    )
    .await;
    assert_eq!(node["node"]["replyTo"]["databaseId"], opening["databaseId"]);
    let pull = graphql(&api, doc!("pullOfNode"), &json!({"id": thread})).await;
    assert_eq!(
        pull["node"]["pullRequest"]["repository"]["nameWithOwner"],
        "acme/public"
    );

    let context = graphql(&api, doc!("contextThreads"), &vars).await;
    let connection = &context["repository"]["pullRequest"]["reviewThreads"];
    assert_eq!(connection["pageInfo"]["hasNextPage"], true);
    assert_eq!(
        connection["edges"][0]["node"]["recent"]["nodes"][0]["body"],
        "Reply"
    );
    assert_eq!(
        connection["edges"][0]["node"]["recent"]["pageInfo"]["hasPreviousPage"],
        true
    );
    let mut next = vars.clone();
    next["after"] = connection["pageInfo"]["endCursor"].clone();
    let next = graphql(&api, doc!("threads"), &next).await;
    let connection = &next["repository"]["pullRequest"]["reviewThreads"];
    assert_eq!(connection["nodes"], json!([{"isResolved": false}]));
    assert_eq!(connection["pageInfo"]["hasNextPage"], false);
    let bodies = graphql(&api, doc!("reviewBodies"), &vars).await;
    assert_eq!(
        bodies["repository"]["pullRequest"]["reviews"]["nodes"][0]["body"],
        "Review body"
    );
    let plan = graphql(&api, doc!("planThreads"), &vars).await;
    assert_eq!(
        plan["repository"]["pullRequest"]["reviewThreads"]["nodes"][0]["recent"]["nodes"][1]["body"],
        "Reply"
    );
    let implement = graphql(&api, doc!("implementPull"), &vars).await;
    assert_eq!(
        implement["repository"]["pullRequest"]["reviewThreads"]["nodes"][0]["recent"]["totalCount"],
        2
    );
}

#[tokio::test]
async fn changes_to_the_head_ref_move_or_outdate_line_threads() {
    let server = fixture_server().await;
    let client = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let add = json!({"event": "COMMENT", "comments": [
        {"path": "src/feature.txt", "line": 1, "body": "Keep this thread"},
        {"path": "src/feature.txt", "line": 2, "body": "Outdate this thread"}
    ]});
    rest!(
        client,
        POST,
        format!("{PULL}/reviews"),
        "pulls/create-review",
        200,
        add
    );
    let first = head_sha(&server);
    update_feature(&server, "insert\nfirst\nchanged\nlast\n");
    let api = Graphql::new(client);
    let vars = json!({"owner": "acme", "name": "public", "number": 1});
    let data = graphql(&api, doc!("threadOpenings"), &vars).await;
    let threads = &data["repository"]["pullRequest"]["reviewThreads"]["nodes"];
    assert_eq!(threads[0]["line"], 2);
    assert_eq!(threads[0]["originalLine"], 1);
    assert_eq!(threads[0]["isOutdated"], false);
    assert_eq!(threads[1]["originalLine"], 2);
    assert_eq!(threads[1]["isOutdated"], true);
    assert!(threads[1]["line"].is_null());

    // When the head is force-pushed back to the first commit, which keeps the line of the first
    // thread
    reset_feature(&server, &first);

    // Then the thread follows its line back to line 1, as live rust-lang/rust comment 4809873958
    // of pull request 167079 kept its line through a force push that changed its file (gh api GET,
    // 2026-12-06)
    let data = graphql(&api, doc!("threadOpenings"), &vars).await;
    let threads = &data["repository"]["pullRequest"]["reviewThreads"]["nodes"];
    assert_eq!(threads[0]["isOutdated"], false);
    assert_eq!(threads[0]["line"], 1);
}

#[tokio::test]
async fn a_thread_of_a_pending_review_after_a_force_push_goes_on_the_head() {
    // Given alice's pending review on a second commit of the head, and a force push of the head
    // back to its first commit
    let server = fixture_server().await;
    let client = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let api = Graphql::new(client.clone());
    let first = head_sha(&server);
    update_feature(&server, "insert\nfirst\nchanged\nlast\n");
    let review = rest!(
        client,
        POST,
        format!("{PULL}/reviews"),
        "pulls/create-review",
        200,
        json!({})
    );
    reset_feature(&server, &first);

    // When alice adds a thread on line 1 of src/feature.txt to that review, which names no
    // commit, as AddPullRequestReviewThreadInput has no commit field
    let add = "mutation($review: ID!) {addPullRequestReviewThread(input: {pullRequestReviewId: \
               $review, path: \"src/feature.txt\", line: 1, body: \"Here\"}) {thread {id}}}";
    graphql(&api, add, &json!({"review": review["node_id"]})).await;

    // Then the thread is on line 1 of the head, the only commit of the pull request it can take
    let comments = rest!(
        client,
        GET,
        format!("{PULL}/comments"),
        "pulls/list-review-comments",
        200
    );
    assert_eq!(
        [
            &comments[0]["line"],
            &comments[0]["commit_id"],
            &comments[0]["original_commit_id"]
        ],
        [&json!(1), &json!(first), &json!(first)]
    );
}

#[tokio::test]
async fn a_comment_on_an_older_commit_takes_the_later_changes_of_its_line() {
    // Given a pull request whose head moved past its first commit with a change of line 2 of
    // src/feature.txt and a new line above it
    let server = fixture_server().await;
    let client = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let first = head_sha(&server);
    update_feature(&server, "insert\nfirst\nchanged\nlast\n");
    let head = head_sha(&server);

    // When a review comments on lines 1 and 2 of that first commit
    let add = json!({"event": "COMMENT", "commit_id": first, "comments": [
        {"path": "src/feature.txt", "line": 1, "body": "Kept line"},
        {"path": "src/feature.txt", "line": 2, "body": "Changed line"}
    ]});
    rest!(
        client,
        POST,
        format!("{PULL}/reviews"),
        "pulls/create-review",
        200,
        add
    );

    // Then the comment on line 1 is on line 2 of the head, the comment on line 2 is outdated
    // and keeps the commit it was made on, as live GitHub answers an outdated comment with the
    // commit it had when it became outdated (cli/cli pull request 15268, gh api GET, 2026-12-06),
    // and both keep their first line and commit
    let comments = rest!(
        client,
        GET,
        format!("{PULL}/comments"),
        "pulls/list-review-comments",
        200
    );
    let place = |c: &Value| {
        [
            c["line"].clone(),
            c["original_line"].clone(),
            c["commit_id"].clone(),
            c["original_commit_id"].clone(),
        ]
    };
    assert_eq!(
        place(&comments[0]),
        [json!(2), json!(1), json!(head), json!(first)]
    );
    assert_eq!(
        place(&comments[1]),
        [Value::Null, json!(2), json!(first), json!(first)]
    );
}
