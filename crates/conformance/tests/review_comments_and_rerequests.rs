#[path = "../../api-reviews/tests/support/conformance.rs"]
#[expect(dead_code, reason = "each test file uses a part of the shared support")]
mod support;

use http::{Method, StatusCode};
use hubdouble_api_reviews::OutdatedAt;
use hubdouble_git::{EntryMode, FileChange, Signature};
use hubdouble_model::{ApiError, Issue, Team, node_id};
use hubdouble_store::{Deleted, Issues, Repos, Teams};
use hubdouble_testkit::{GoGithub, TestServer, fixture};
use serde_json::{Value, json};
use support::{
    PULL, TOKEN, api_call, check, drain, field_id, fixture_server, head_sha, reset_feature,
    update_feature, webhook,
};

const LINE_FIELDS: [&str; 7] = [
    "line",
    "original_line",
    "start_line",
    "original_start_line",
    "side",
    "start_side",
    "subject_type",
];

fn add_second_pull(server: &TestServer) {
    let services = server.server.services();
    services
        .store
        .update_quiet(|tx| {
            let first = tx
                .table::<Issues>()
                .by_number(fixture::PUBLIC_REPO_ID, 1)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            let mut second = Issue::clone(&first);
            second.id = tx.next_id();
            second.node_id = node_id::entity(node_id::ISSUE, second.id);
            second.number = 2;
            if let Some(pull) = second.pull.as_mut() {
                pull.id = tx.next_id();
                pull.node_id = node_id::entity(node_id::PULL_REQUEST, pull.id);
            }
            tx.table_mut::<Issues>().insert(second)?;
            Ok(())
        })
        .unwrap_or_else(|error| panic!("add a second pull request: {error}"));
}

fn push_other_file(server: &TestServer) -> String {
    push(
        server,
        &[FileChange::Write {
            path: "src/other.txt".to_owned(),
            data: b"other\n".as_slice().into(),
            mode: EntryMode::File,
        }],
    )
}

fn push(server: &TestServer, changes: &[FileChange]) -> String {
    let services = server.server.services();
    services
        .store
        .update(|tx| {
            let git = &services.git;
            let repo = fixture::PUBLIC_REPO_ID;
            let head = git.resolve_ref(tx, repo, "refs/heads/feature")?;
            let signature = Signature::seed();
            let new = git.commit(
                tx,
                repo,
                fixture::ALICE_ID,
                "feature",
                Some(head),
                changes,
                "Change the files",
                &signature,
                &signature,
                false,
            )?;
            let mut issue = tx
                .table::<Issues>()
                .by_number(repo, 1)
                .map(|issue| Issue::clone(issue))
                .ok_or_else(ApiError::not_found)?;
            if let Some(pull) = issue.pull.as_mut() {
                pull.head.sha = new.to_string();
            }
            tx.table_mut::<Issues>().replace(issue)?;
            git.update_ref(
                tx,
                repo,
                fixture::ALICE_ID,
                "refs/pull/1/head",
                Some(head),
                Some(new),
                true,
            )?;
            Ok(new.to_string())
        })
        .unwrap_or_else(|error| panic!("push to feature: {error}"))
}

fn fast_forward_main(server: &TestServer, to: &str) {
    let services = server.server.services();
    services
        .store
        .update(|tx| {
            let git = &services.git;
            let repo = fixture::PUBLIC_REPO_ID;
            let main = git.resolve_ref(tx, repo, "refs/heads/main")?;
            let to = to.parse()?;
            git.update_ref(
                tx,
                repo,
                fixture::ALICE_ID,
                "refs/heads/main",
                Some(main),
                Some(to),
                false,
            )?;
            Ok(())
        })
        .unwrap_or_else(|error| panic!("fast-forward main: {error}"));
}

fn add_team_without_access(server: &TestServer, slug: &str, child_of_reviewers: bool) {
    let services = server.server.services();
    services
        .store
        .update_quiet(|tx| {
            let reviewers = tx
                .table::<Teams>()
                .by_slug(fixture::ORG_ID, "review-team")
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            let mut team = Team::clone(&reviewers);
            team.id = tx.next_id();
            team.node_id = node_id::entity(node_id::TEAM, team.id);
            slug.clone_into(&mut team.name);
            slug.clone_into(&mut team.slug);
            team.repos = Vec::new();
            team.parent_id = child_of_reviewers.then_some(reviewers.id);
            tx.table_mut::<Teams>().insert(team)?;
            Ok(())
        })
        .unwrap_or_else(|error| panic!("add a team: {error}"));
}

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

    // Then only the review's comments come, oldest first, without the line and subject fields, and marked as not
    // made by Copilot, as live cli/cli review 6110298273 marks a person's comment
    let bodies: Vec<&Value> = all.as_array().unwrap().iter().map(|c| &c["body"]).collect();
    assert_eq!(bodies, [&json!("First"), &json!("Second")]);
    for comment in all.as_array().unwrap() {
        assert_eq!(comment["pull_request_review_id"], review);
        assert_eq!(comment["user"]["login"], fixture::ALICE);
        assert_eq!(comment["is_copilot_code_review"], false);
        assert_eq!(comment["copilot_code_review_sources"], json!([]));
        assert_eq!(
            comment.get("copilot_code_review_severity"),
            Some(&Value::Null)
        );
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
    // Given alice's pending review with a comment on pull request 1, and a pull request 2
    let server = fixture_server().await;
    add_second_pull(&server);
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

    // When alice, bob, and requests through the other pull request or an absent review list it
    let own = alice.get(&path).await;
    let other = bob.get(&path).await;
    let second_pull = "repos/acme/public/pulls/2";
    let second = alice.get(&format!("{second_pull}/reviews")).await;
    let wrong_pull = alice
        .get(&format!("{second_pull}/reviews/{id}/comments"))
        .await;
    let absent = alice.get(&format!("{PULL}/reviews/1/comments")).await;

    // Then only alice sees the draft comment through its own pull request, and the others answer 404
    assert_eq!(
        check(&own, 200, "pulls/list-comments-for-review")[0]["body"],
        "Draft"
    );
    assert_eq!(check(&second, 200, "pulls/list-reviews"), json!([]));
    for answer in [&other, &wrong_pull, &absent] {
        let body = check(answer, 404, "pulls/list-comments-for-review");
        assert_eq!(
            body["documentation_url"],
            "https://docs.github.com/rest/pulls/reviews#list-comments-for-a-pull-request-review",
            "{body}"
        );
    }
}

#[tokio::test]
async fn outdated_and_file_comments_list_at_position_one() {
    // Given a review whose two line comments a later push outdates, and a comment on a whole file
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let sha = head_sha(&server);
    let review = review_with_two_comments(&alice, &sha).await;
    let file = json!({"body": "File", "commit_id": sha, "path": "src/feature.txt", "subject_type": "file"});
    let on_file = api_call(
        &alice,
        Method::POST,
        &format!("{PULL}/comments"),
        Some(&file),
        ("pulls/create-review-comment", 201),
    )
    .await;
    update_feature(&server, "other\nmiddle\nend\n");

    // When both reviews' comments are listed
    let outdated = alice
        .get(&format!("{PULL}/reviews/{review}/comments"))
        .await;
    let whole_file = alice
        .get(&format!(
            "{PULL}/reviews/{}/comments",
            field_id(&on_file, "pull_request_review_id")
        ))
        .await;

    // Then each outdated comment has position 1 and keeps its original position and its commit, and the file
    // comment has 1 for both, as live GitHub answers (33 outdated line comments and 7 file comments of
    // rust-lang/rust, and the outdated comment 4633186866 of cli/cli review 5980848725, 2026-12-02)
    let outdated = check(&outdated, 200, "pulls/list-comments-for-review");
    let originals: Vec<&Value> = outdated
        .as_array()
        .unwrap()
        .iter()
        .map(|c| &c["original_position"])
        .collect();
    assert_eq!(originals.len(), 2);
    for comment in outdated.as_array().unwrap() {
        assert_eq!(comment["position"], 1, "{comment}");
        assert_eq!(comment["commit_id"], json!(sha), "{comment}");
    }
    assert_ne!(originals[0], originals[1]);
    let whole_file = check(&whole_file, 200, "pulls/list-comments-for-review");
    assert_eq!(whole_file[0]["position"], 1);
    assert_eq!(whole_file[0]["original_position"], 1);
}

#[tokio::test]
async fn every_review_comment_answer_gives_an_outdated_comment_position_one_and_its_commit() {
    // Given a review whose two line comments one push moves and a later push outdates
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let sha = head_sha(&server);
    review_with_two_comments(&alice, &sha).await;
    update_feature(&server, "insert\nfirst\nmiddle\nlast\n");
    let moved = head_sha(&server);
    update_feature(&server, "other\nmiddle\nend\n");
    assert_ne!(head_sha(&server), moved);

    // When the comments are read one by one, through the pull request and through the repository
    let of_pull = alice.get(&format!("{PULL}/comments")).await;
    let of_pull = check(&of_pull, 200, "pulls/list-review-comments");
    let of_repo = alice.get("repos/acme/public/pulls/comments").await;
    let of_repo = check(&of_repo, 200, "pulls/list-review-comments-for-repo");
    let mut one_by_one = Vec::new();
    for comment in of_pull.as_array().unwrap() {
        let path = format!("repos/acme/public/pulls/comments/{}", comment["id"]);
        let answer = alice.get(&path).await;
        one_by_one.push(check(&answer, 200, "pulls/get-review-comment"));
    }

    // Then each answer gives each outdated comment position 1 and the commit it had when the push
    // outdated it, neither the head nor the commit it was made on, as live cli/cli comments
    // 4814277855 and 4814277841 of pull request 15268 answer on all three routes (position 1, commit
    // dea5a19 while the head is f331803) and live rust-lang/rust comment 4680735045 answers commit
    // 9c04d1ae while its original commit is 82dd8063 (gh api GET, 2026-12-06)
    let answers = [of_pull.clone(), of_repo, Value::Array(one_by_one)];
    for answer in &answers {
        let comments = answer.as_array().unwrap();
        assert_eq!(comments.len(), 2, "{answer}");
        for comment in comments {
            assert_eq!(comment["line"], Value::Null, "{comment}");
            assert_eq!(comment["position"], 1, "{comment}");
            assert_eq!(comment["commit_id"], json!(moved), "{comment}");
            assert_eq!(comment["original_commit_id"], json!(sha), "{comment}");
        }
    }
}

#[tokio::test]
async fn a_force_push_that_keeps_the_lines_of_comments_moves_them() {
    // Given a commit off the first head that inserts a line above the file, a head reset to the
    // first commit and moved one commit on, and comments on its lines 1 and 3
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let first = head_sha(&server);
    update_feature(&server, "insert\nfirst\nmiddle\nlast\n");
    let elsewhere = head_sha(&server);
    reset_feature(&server, &first);
    update_feature(&server, "first\nmiddle\nlast\nend\n");
    let review = review_with_two_comments(&alice, &head_sha(&server)).await;

    // When the head is force-pushed to the other commit, which keeps both lines one line lower
    reset_feature(&server, &elsewhere);
    let answer = alice.get(&format!("{PULL}/comments")).await;

    // Then neither comment is outdated: each is on its line in the new head, as live
    // rust-lang/rust comment 4809873958 of pull request 167079 stayed on its line, moved from 91
    // to 92, through a force push that changed its file (gh api GET, 2026-12-06)
    let listed = check(&answer, 200, "pulls/list-review-comments");
    let lines: Vec<(&Value, &Value)> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (&c["line"], &c["commit_id"]))
        .collect();
    assert_eq!(
        lines,
        [
            (&json!(2), &json!(elsewhere)),
            (&json!(4), &json!(elsewhere))
        ],
        "{listed}"
    );
    let of_review = alice
        .get(&format!("{PULL}/reviews/{review}/comments"))
        .await;
    let of_review = check(&of_review, 200, "pulls/list-comments-for-review");
    assert_eq!(of_review[0]["position"], 2, "{of_review}");
}

#[tokio::test]
async fn comments_that_a_push_moves_and_keeps_list_their_new_diff_position() {
    // Given comments on the first and last line of src/feature.txt, a file the pull request adds, so its diff is
    // one hunk of added lines where line n is at position n
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let review = review_with_two_comments(&alice, &head_sha(&server)).await;

    // When a push inserts a line above both, and the review's comments are listed
    update_feature(&server, "insert\nfirst\nmiddle\nlast\n");
    let answer = alice
        .get(&format!("{PULL}/reviews/{review}/comments"))
        .await;

    // Then each comment has the position of its moved line in the new diff and the new head as its commit, and
    // keeps its original position, as the comment 4633186860 of cli/cli review 5980848725 moved to the new head
    let listed = check(&answer, 200, "pulls/list-comments-for-review");
    let positions: Vec<(&Value, &Value)> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (&c["position"], &c["original_position"]))
        .collect();
    assert_eq!(
        positions,
        [(&json!(2), &json!(1)), (&json!(4), &json!(3))],
        "{listed}"
    );
    for comment in listed.as_array().unwrap() {
        assert_eq!(comment["commit_id"], json!(head_sha(&server)), "{comment}");
    }
}

#[tokio::test]
async fn a_base_push_that_shortens_the_diff_moves_the_position_of_a_comment() {
    // Given a pull request that adds a file of ten lines in one commit and an eleventh line in the next, and a
    // comment on line 11, which the diff of the whole added file shows at position 11
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let ten = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
    update_feature(&server, ten);
    let first = head_sha(&server);
    update_feature(&server, &format!("{ten}11\n"));
    let comment = json!({"body": "Last", "commit_id": head_sha(&server), "path": "src/feature.txt", "line": 11, "side": "RIGHT"});
    let created = api_call(
        &alice,
        Method::POST,
        &format!("{PULL}/comments"),
        Some(&comment),
        ("pulls/create-review-comment", 201),
    )
    .await;
    assert_eq!(created["position"], 11);

    // When the base fast-forwards to the first commit, and the comment's review is listed
    fast_forward_main(&server, &first);
    let answer = alice
        .get(&format!(
            "{PULL}/reviews/{}/comments",
            field_id(&created, "pull_request_review_id")
        ))
        .await;

    // Then the diff is one hunk with lines 8 to 10 as context, and the comment is at position 4, the fourth line
    // below the hunk header, as GitHub defines position
    let listed = check(&answer, 200, "pulls/list-comments-for-review");
    assert_eq!(listed[0]["position"], 4, "{listed}");
    assert_eq!(listed[0]["original_position"], 11, "{listed}");
}

#[tokio::test]
async fn a_comment_that_one_push_moves_and_a_later_push_outdates_keeps_the_commit_it_moved_to() {
    // Given comments on the first and last line of src/feature.txt, and a push that inserts a line above both
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let created = head_sha(&server);
    let review = review_with_two_comments(&alice, &created).await;
    update_feature(&server, "insert\nfirst\nmiddle\nlast\n");
    let moved = head_sha(&server);

    // When a second push changes the first line, and the review's comments are listed
    update_feature(&server, "insert\nchanged\nmiddle\nlast\n");
    let head = head_sha(&server);
    let answer = alice
        .get(&format!("{PULL}/reviews/{review}/comments"))
        .await;

    // Then the outdated comment keeps the commit the first push moved it to, and the other is on the head, as
    // live rust-lang/rust comment 4680735045 of review 6040071568 keeps a commit between its original and the
    // head (gh api GET, 2026-12-02)
    let listed = check(&answer, 200, "pulls/list-comments-for-review");
    let commits: Vec<(&Value, &Value, &Value)> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (&c["position"], &c["commit_id"], &c["original_commit_id"]))
        .collect();
    assert_eq!(
        commits,
        [
            (&json!(1), &json!(moved), &json!(created)),
            (&json!(4), &json!(head), &json!(created))
        ],
        "{listed}"
    );
}

#[tokio::test]
async fn deleting_the_repository_drops_the_commits_of_its_outdated_threads() {
    // Given a review comment that a push outdated
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    review_with_two_comments(&alice, &head_sha(&server)).await;
    update_feature(&server, "other\nmiddle\nend\n");
    let store = &server.server.services().store;
    let rows = |store: &hubdouble_store::Store| {
        store
            .view(|tx| Ok(tx.table::<OutdatedAt>().iter().count()))
            .unwrap_or_else(|e| panic!("read the outdated threads: {e}"))
    };
    assert_eq!(rows(store), 2);

    // When the repository is deleted
    store
        .update(|tx| {
            let repo = tx
                .table::<Repos>()
                .get(fixture::PUBLIC_REPO_ID)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            tx.delete(&Deleted::Repo(repo))
        })
        .unwrap_or_else(|e| panic!("delete acme/public: {e}"));

    // Then no row is left
    assert_eq!(rows(store), 0);
}

#[tokio::test]
async fn a_push_that_leaves_the_commented_file_moves_its_comments_to_the_head() {
    // Given line comments on the first and last line of src/feature.txt, and a comment on the whole file
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let created = head_sha(&server);
    let review = review_with_two_comments(&alice, &created).await;
    let file = json!({"body": "File", "commit_id": created, "path": "src/feature.txt", "subject_type": "file"});
    let on_file = api_call(
        &alice,
        Method::POST,
        &format!("{PULL}/comments"),
        Some(&file),
        ("pulls/create-review-comment", 201),
    )
    .await;

    // When a push adds another file, a later push changes the first line, and the reviews' comments are listed
    let other = push_other_file(&server);
    let file_review = field_id(&on_file, "pull_request_review_id");
    let after_other = alice
        .get(&format!("{PULL}/reviews/{file_review}/comments"))
        .await;
    update_feature(&server, "changed\nmiddle\nlast\n");
    let head = head_sha(&server);
    let lines = alice
        .get(&format!("{PULL}/reviews/{review}/comments"))
        .await;
    let whole_file = alice
        .get(&format!("{PULL}/reviews/{file_review}/comments"))
        .await;

    // Then each push moves every comment it keeps to its head, as GitHub moved cli/cli comment 4633186860 to a head
    // that did not change its file (pull 15100, gh api GET, 2026-12-02), and the comment that the second push
    // outdates keeps the head of the first
    let after_other = check(&after_other, 200, "pulls/list-comments-for-review");
    assert_eq!(after_other[0]["commit_id"], json!(other), "{after_other}");
    let lines = check(&lines, 200, "pulls/list-comments-for-review");
    let commits: Vec<(&Value, &Value)> = lines
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (&c["position"], &c["commit_id"]))
        .collect();
    assert_eq!(
        commits,
        [(&json!(1), &json!(other)), (&json!(3), &json!(head))],
        "{lines}"
    );
    let whole_file = check(&whole_file, 200, "pulls/list-comments-for-review");
    assert_eq!(whole_file[0]["commit_id"], json!(head), "{whole_file}");
    assert_eq!(whole_file[0]["original_commit_id"], json!(created));
    assert_eq!(whole_file[0]["position"], 1);
}

async fn file_comment(alice: &GoGithub, sha: &str) -> i64 {
    let file = json!({"body": "File", "commit_id": sha, "path": "src/feature.txt", "subject_type": "file"});
    let created = api_call(
        alice,
        Method::POST,
        &format!("{PULL}/comments"),
        Some(&file),
        ("pulls/create-review-comment", 201),
    )
    .await;
    field_id(&created, "pull_request_review_id")
}

#[tokio::test]
async fn a_file_comment_stays_on_the_head_before_a_push_that_removes_its_file() {
    // Given a comment on the whole of src/feature.txt
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let created = head_sha(&server);
    let review = file_comment(&alice, &created).await;

    // When a push removes the file, a later push adds another file, and the comment's review is listed
    push(
        &server,
        &[FileChange::Delete {
            path: "src/feature.txt".to_owned(),
        }],
    );
    push_other_file(&server);
    let answer = alice
        .get(&format!("{PULL}/reviews/{review}/comments"))
        .await;

    // Then the comment keeps its path and the head before the removal, as no later commit holds the file
    let listed = check(&answer, 200, "pulls/list-comments-for-review");
    assert_eq!(listed[0]["path"], "src/feature.txt", "{listed}");
    assert_eq!(listed[0]["commit_id"], json!(created), "{listed}");
    assert_eq!(listed[0]["position"], 1, "{listed}");
}

#[tokio::test]
async fn a_file_comment_follows_a_push_that_turns_its_file_into_a_symlink() {
    // Given a comment on the whole of src/feature.txt
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let created = head_sha(&server);
    let review = file_comment(&alice, &created).await;

    // When a push replaces the file with a symlink at the same path, and the comment's review is listed
    let linked = push(
        &server,
        &[FileChange::Write {
            path: "src/feature.txt".to_owned(),
            data: b"other.txt".as_slice().into(),
            mode: EntryMode::Symlink,
        }],
    );
    let answer = alice
        .get(&format!("{PULL}/reviews/{review}/comments"))
        .await;

    // Then the path still exists, so the comment is on the new head
    let listed = check(&answer, 200, "pulls/list-comments-for-review");
    assert_eq!(listed[0]["path"], "src/feature.txt", "{listed}");
    assert_eq!(listed[0]["commit_id"], json!(linked), "{listed}");
}

#[tokio::test]
async fn a_rerequest_takes_a_team_that_reaches_the_repository_through_its_parent() {
    // Given a child of the review team, which has write access to the repository, without access of its own
    let server = fixture_server().await;
    add_team_without_access(&server, "child-reviewers", true);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);

    // When bob rerequests the child team
    let pull = api_call(
        &bob,
        Method::POST,
        &format!("{PULL}/requested_reviewers/rerequest"),
        Some(&json!({"team_reviewers": ["child-reviewers"]})),
        ("pulls/rerequest-reviewers", 201),
    )
    .await;

    // Then it is requested, as GitHub gives a nested team the repository access of its parents
    // (https://docs.github.com/en/organizations/organizing-members-into-teams/about-teams#nested-teams)
    assert_eq!(
        pull["requested_teams"][0]["slug"], "child-reviewers",
        "{pull}"
    );
}

#[tokio::test]
async fn a_file_comment_follows_a_push_that_renames_its_file() {
    // Given a comment on the whole of src/feature.txt
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let created = head_sha(&server);
    let review = file_comment(&alice, &created).await;

    // When a push renames the file with its content unchanged, and the comment's review is listed
    let renamed = push(
        &server,
        &[
            FileChange::Delete {
                path: "src/feature.txt".to_owned(),
            },
            FileChange::Write {
                path: "src/renamed.txt".to_owned(),
                data: b"first\nmiddle\nlast\n".as_slice().into(),
                mode: EntryMode::File,
            },
        ],
    );
    let answer = alice
        .get(&format!("{PULL}/reviews/{review}/comments"))
        .await;

    // Then the comment is on the new path at the new head
    let listed = check(&answer, 200, "pulls/list-comments-for-review");
    assert_eq!(listed[0]["path"], "src/renamed.txt", "{listed}");
    assert_eq!(listed[0]["commit_id"], json!(renamed), "{listed}");
    assert_eq!(listed[0]["original_commit_id"], json!(created), "{listed}");
}

#[tokio::test]
async fn a_comment_that_a_rename_outdates_keeps_the_path_of_its_commit() {
    // Given a base with a 20-line src/long.txt, a head that replaces it with src/moved.txt whose line 20 differs,
    // and a comment on line 1 of src/moved.txt, which the diff shows as added
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let long = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19\n20\n";
    let changed = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19\ntwenty\n";
    let write = |path: &str, text: &str| FileChange::Write {
        path: path.to_owned(),
        data: text.as_bytes().into(),
        mode: EntryMode::File,
    };
    let delete = |path: &str| FileChange::Delete {
        path: path.to_owned(),
    };
    let base = push(&server, &[write("src/long.txt", long)]);
    fast_forward_main(&server, &base);
    let moved = push(
        &server,
        &[delete("src/long.txt"), write("src/moved.txt", changed)],
    );
    let comment = json!({"body": "First", "commit_id": moved, "path": "src/moved.txt", "line": 1, "side": "RIGHT"});
    let created = api_call(
        &alice,
        Method::POST,
        &format!("{PULL}/comments"),
        Some(&comment),
        ("pulls/create-review-comment", 201),
    )
    .await;

    // When a push renames src/moved.txt back to src/long.txt unchanged, so the diff shows only the hunk around
    // line 20, and the comment's review is listed
    push(
        &server,
        &[delete("src/moved.txt"), write("src/long.txt", changed)],
    );
    let answer = alice
        .get(&format!(
            "{PULL}/reviews/{}/comments",
            field_id(&created, "pull_request_review_id")
        ))
        .await;

    // Then the outdated comment keeps the path that its commit holds, as the description makes path the file
    // commented on and commit_id the commit of the comment
    let listed = check(&answer, 200, "pulls/list-comments-for-review");
    assert_eq!(listed[0]["position"], 1, "{listed}");
    assert_eq!(listed[0]["commit_id"], json!(moved), "{listed}");
    assert_eq!(listed[0]["path"], "src/moved.txt", "{listed}");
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
async fn a_rerequest_asks_a_reviewer_again_and_sends_review_requested() {
    // Given alice reviewed the pull request, which took her off its requested reviewers
    let server = fixture_server().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let requested = format!("{PULL}/requested_reviewers");
    api_call(
        &bob,
        Method::POST,
        &requested,
        Some(&json!({"reviewers": [fixture::ALICE]})),
        ("pulls/request-reviewers", 201),
    )
    .await;
    api_call(
        &alice,
        Method::POST,
        &format!("{PULL}/reviews"),
        Some(&json!({"event": "APPROVE"})),
        ("pulls/create-review", 200),
    )
    .await;
    drain(&server).await;

    // When bob rerequests her review and the review team's
    let body = json!({"reviewers": [fixture::ALICE], "team_reviewers": ["review-team"]});
    let pull = api_call(
        &bob,
        Method::POST,
        &format!("{requested}/rerequest"),
        Some(&body),
        ("pulls/rerequest-reviewers", 201),
    )
    .await;

    // Then both are requested again, and each request sends pull_request review_requested
    assert_eq!(pull["requested_reviewers"][0]["login"], fixture::ALICE);
    assert_eq!(pull["requested_teams"][0]["slug"], "review-team");
    let listed = api_call(
        &bob,
        Method::GET,
        &requested,
        None,
        ("pulls/list-requested-reviewers", 200),
    )
    .await;
    assert_eq!(listed["users"][0]["login"], fixture::ALICE);
    let deliveries = drain(&server).await;
    let payload = webhook(&deliveries, "pull_request", "review_requested");
    assert_eq!(payload["sender"]["login"], fixture::BOB);
    let reviewers: Vec<Value> = deliveries
        .iter()
        .map(hubdouble_testkit::Delivery::json)
        .filter(|p| p["action"] == "review_requested")
        .map(|p| {
            p.get("requested_reviewer").map_or_else(
                || p["requested_team"]["slug"].clone(),
                |u| u["login"].clone(),
            )
        })
        .collect();
    assert_eq!(reviewers, [json!(fixture::ALICE), json!("review-team")]);
}

#[tokio::test]
async fn a_rerequest_of_a_pending_reviewer_renews_the_request() {
    // Given alice and the review team, both requested and not yet reviewing
    let server = fixture_server().await;
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let requested = format!("{PULL}/requested_reviewers");
    let both = json!({"reviewers": [fixture::ALICE], "team_reviewers": ["review-team"]});
    api_call(
        &bob,
        Method::POST,
        &requested,
        Some(&both),
        ("pulls/request-reviewers", 201),
    )
    .await;
    drain(&server).await;

    // When bob rerequests both
    let pull = api_call(
        &bob,
        Method::POST,
        &format!("{requested}/rerequest"),
        Some(&both),
        ("pulls/rerequest-reviewers", 201),
    )
    .await;

    // Then both stay requested, and each request is removed and sent again, as the description says the reviews
    // "will be rerequested" and the endpoint "triggers notifications", and as the cli/cli pull 15100 timeline shows a
    // pending request to babakks removed and requested again one second apart (gh api GET, 2026-12-02)
    assert_eq!(pull["requested_reviewers"][0]["login"], fixture::ALICE);
    assert_eq!(pull["requested_teams"][0]["slug"], "review-team");
    let deliveries = drain(&server).await;
    let actions: Vec<Value> = deliveries
        .iter()
        .map(hubdouble_testkit::Delivery::json)
        .filter(|p| p.get("requested_reviewer").is_some() || p.get("requested_team").is_some())
        .map(|p| p["action"].clone())
        .collect();
    assert_eq!(
        actions,
        [
            json!("review_request_removed"),
            json!("review_request_removed"),
            json!("review_requested"),
            json!("review_requested")
        ]
    );
    webhook(&deliveries, "pull_request", "review_request_removed");
    webhook(&deliveries, "pull_request", "review_requested");
}

#[tokio::test]
async fn a_rerequest_refuses_a_reviewer_without_write_access_and_changes_nothing() {
    // Given carol, who can only read the repository
    let server = fixture_server().await;
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let path = format!("{PULL}/requested_reviewers/rerequest");

    // When bob rerequests carol beside alice, an unknown team, nobody, and alice in bodies of the wrong shape
    let carol = bob
        .call_json(
            Method::POST,
            &path,
            &json!({"reviewers": [fixture::ALICE, fixture::CAROL]}),
        )
        .await;
    let team = bob
        .call_json(Method::POST, &path, &json!({"team_reviewers": ["absent"]}))
        .await;
    let neither = bob.call_json(Method::POST, &path, &json!({})).await;
    let request = bob
        .call_json(
            Method::POST,
            &format!("{PULL}/requested_reviewers"),
            &json!({}),
        )
        .await;
    let array = bob
        .call_json(Method::POST, &path, &json!([[fixture::ALICE], []]))
        .await;
    let null_teams = bob
        .call_json(
            Method::POST,
            &path,
            &json!({"reviewers": [fixture::ALICE], "team_reviewers": null}),
        )
        .await;
    let number = bob
        .call_json(Method::POST, &path, &json!({"reviewers": [7]}))
        .await;

    // Then each answers 422, as the description needs an object whose reviewers or team_reviewers is an array of
    // strings, and nobody is requested
    for answer in [
        &carol,
        &team,
        &neither,
        &request,
        &array,
        &null_teams,
        &number,
    ] {
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let listed = api_call(
        &bob,
        Method::GET,
        &format!("{PULL}/requested_reviewers"),
        None,
        ("pulls/list-requested-reviewers", 200),
    )
    .await;
    assert_eq!(listed, json!({"users": [], "teams": []}));
    assert!(drain(&server).await.is_empty());
}

#[tokio::test]
async fn only_the_author_or_a_collaborator_rerequests_and_only_a_team_with_access_is_requested() {
    // Given carol, who has no role on the public repository and did not open its pull request, and a team of the
    // organization without access to the repository
    let server = fixture_server().await;
    add_team_without_access(&server, "elsewhere", false);
    let carol = GoGithub::new(&server).with_token(fixture::CAROL_TOKEN);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let path = format!("{PULL}/requested_reviewers/rerequest");

    // When carol rerequests alice and asks for a Copilot review, and bob, the author, rerequests the team without
    // access
    let stranger = carol
        .call_json(Method::POST, &path, &json!({"reviewers": [fixture::ALICE]}))
        .await;
    let copilot = carol
        .call(Method::POST, &format!("{PULL}/copilot-code-review"))
        .await;
    let requested = format!("{PULL}/requested_reviewers");
    let alice = json!({"reviewers": [fixture::ALICE]});
    let request = carol.call_json(Method::POST, &requested, &alice).await;
    let team = bob
        .call_json(
            Method::POST,
            &path,
            &json!({"team_reviewers": ["elsewhere"]}),
        )
        .await;

    // Then carol is forbidden for both, without a Copilot failure_reason, as the description leaves it out for an
    // authorization failure other than a flagged actor, the team is refused as GitHub refuses a team without
    // repository access, and nobody is requested
    let body = check(&stranger, 403, "pulls/rerequest-reviewers");
    assert_eq!(
        body["documentation_url"],
        "https://docs.github.com/rest/pulls/review-requests#rerequest-reviewers-for-a-pull-request"
    );
    let body = check(&copilot, 403, "pulls/request-copilot-code-review");
    assert!(body.get("failure_reason").is_none(), "{body}");
    assert_eq!(
        check(&request, 403, "pulls/request-reviewers")["documentation_url"],
        "https://docs.github.com/rest/pulls/review-requests#request-reviewers-for-a-pull-request"
    );
    assert_eq!(team.status, StatusCode::UNPROCESSABLE_ENTITY);
    let listed = api_call(
        &bob,
        Method::GET,
        &format!("{PULL}/requested_reviewers"),
        None,
        ("pulls/list-requested-reviewers", 200),
    )
    .await;
    assert_eq!(listed, json!({"users": [], "teams": []}));
    assert!(drain(&server).await.is_empty());
}

#[tokio::test]
async fn a_copilot_review_request_answers_repository_ineligible_and_changes_nothing() {
    // Given a server without Copilot, and a pull request on which alice and the review team are requested
    let server = fixture_server().await;
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let path = format!("{PULL}/copilot-code-review");
    let requested = api_call(
        &bob,
        Method::POST,
        &format!("{PULL}/requested_reviewers"),
        Some(&json!({"reviewers": [fixture::ALICE], "team_reviewers": ["review-team"]})),
        ("pulls/request-reviewers", 201),
    )
    .await;
    assert_eq!(requested["requested_reviewers"][0]["login"], fixture::ALICE);
    drain(&server).await;

    // When bob asks for a Copilot review without a body, with a null body, with the description's example effort, with
    // an unknown effort, with malformed bodies, and on an absent pull request
    let plain = bob.call(Method::POST, &path).await;
    let null = bob.call_json(Method::POST, &path, &Value::Null).await;
    let example = bob
        .call_json(Method::POST, &path, &json!({"review_effort": "balanced"}))
        .await;
    let unknown = bob
        .call_json(Method::POST, &path, &json!({"review_effort": "unheard-of"}))
        .await;
    let number = bob
        .call_json(Method::POST, &path, &json!({"review_effort": 5}))
        .await;
    let array = bob
        .call_json(Method::POST, &path, &json!(["balanced"]))
        .await;
    let absent = bob
        .call(
            Method::POST,
            "repos/acme/public/pulls/99/copilot-code-review",
        )
        .await;

    // Then a request without an effort answers 422 REPOSITORY_INELIGIBLE, any effort INVALID_REVIEW_EFFORT, as no
    // effort level is available without Copilot, a malformed body 422 without a reason, and the requested reviewers
    // stay, as the description says "Existing human and team review requests on the pull request are left unchanged"
    for answer in [&plain, &null] {
        let body = check(answer, 422, "pulls/request-copilot-code-review");
        assert_eq!(body["failure_reason"], "REPOSITORY_INELIGIBLE");
    }
    for answer in [&example, &unknown] {
        let body = check(answer, 422, "pulls/request-copilot-code-review");
        assert_eq!(body["failure_reason"], "INVALID_REVIEW_EFFORT");
    }
    for answer in [&number, &array] {
        let body = check(answer, 422, "pulls/request-copilot-code-review");
        assert!(body.get("failure_reason").is_none(), "{body}");
    }
    check(&absent, 404, "pulls/request-copilot-code-review");
    let pull = api_call(
        &bob,
        Method::GET,
        &format!("{PULL}/requested_reviewers"),
        None,
        ("pulls/list-requested-reviewers", 200),
    )
    .await;
    assert_eq!(pull["users"][0]["login"], fixture::ALICE, "{pull}");
    assert_eq!(pull["teams"][0]["slug"], "review-team", "{pull}");
    assert!(drain(&server).await.is_empty());
}

#[tokio::test]
async fn the_operations_hide_an_unseen_repository_and_ask_for_pull_requests_permission() {
    // Given an installation token with metadata read only
    let server = fixture_server().await;
    let client = GoGithub::new(&server).with_token(TOKEN);

    for (method, route) in [
        (Method::GET, "1/reviews/8/comments"),
        (Method::POST, "1/requested_reviewers/rerequest"),
        (Method::POST, "1/copilot-code-review"),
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
