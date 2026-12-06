use std::{collections::BTreeMap, sync::Arc};

use http::{Method, StatusCode};
use hubdouble_admin::Registrar;
use hubdouble_git::{CommitNode, EntryMode, FileChange, RefNode, Signature};
use hubdouble_gql::{Args, Ctx, ErrorType, GqlError, Obj, Resolved};
use hubdouble_model::{
    Access, ApiError, Clock, Repo, Review, ReviewState, Token, TokenKind, node_id,
};
use hubdouble_store::{Issues, Reviews, Tokens};
use hubdouble_testkit::{
    Answer, Builder, GoGithub, Graphql, TestServer, fixture, standins, validate,
};
use serde_json::{Value, json};

const PULLS: &str = "repos/acme/public/pulls";
const NUM: &str = "repos/acme/public/pulls/1";
const INSTALLATION_TOKEN: &str = "ghs_fixture_pulls_without_a_grant";
const CONTENTS_TOKEN: &str = "ghs_fixture_pulls_with_contents";
const READY: &str = include_str!("../../../docs/inventory/graphql/ready.graphql");
const PULL_OF_NODE: &str = include_str!("../../../docs/inventory/graphql/pullOfNode.graphql");

fn fixture() -> Builder {
    TestServer::builder()
        .fixture()
        .register(hubdouble_api_pulls::register)
}

fn writer(server: &TestServer) -> GoGithub {
    GoGithub::enterprise(server).with_token(fixture::ALICE_TOKEN)
}

fn seeded(base: &str, draft: bool) -> Value {
    json!({"kind": "pull_request", "repository": "acme/public", "user": "alice",
        "title": format!("Feature against {base}"), "body": "original", "head": "feature", "base": base, "draft": draft})
}

fn checked(operation: &str, status: StatusCode, answer: &Answer) -> Value {
    assert_eq!(answer.status, status, "{operation}: {:?}", answer.json());
    answer.json()
}

async fn edit(client: &GoGithub, path: &str, body: Value) -> Value {
    let answer = client.call_json(Method::PATCH, path, &body).await;
    checked("pulls/update", StatusCode::OK, &answer)
}

async fn get(client: &GoGithub, path: &str, op: &str) -> Value {
    checked(op, StatusCode::OK, &client.get(path).await)
}

#[tokio::test]
async fn a_pull_request_body_takes_at_most_65536_characters() {
    // Given PR 1 seeded with a body of 65536 two-byte characters, and a body of one character
    // more, which GitHub refuses with an `Issue` error of code `custom` on `body`, as client
    // logs of a pull request create show
    let at_limit = "é".repeat(65_536);
    let over = format!("{at_limit}x");
    let mut seed = seeded("main", false);
    seed["body"] = json!(at_limit);
    let server = fixture().entry(seed).start().await;
    let alice = writer(&server);

    // When alice opens and edits a pull request with the longer body, and an admin seeds one
    let created = alice
        .post(
            PULLS,
            &json!({"title": "Over", "head": "feature", "base": "develop", "body": over}),
        )
        .await;
    let edited = alice
        .call_json(Method::PATCH, NUM, &json!({"body": over}))
        .await;
    let mut over_seed = seeded("develop", false);
    over_seed["body"] = json!(over);
    let seeded_over = server
        .admin(Method::POST, "pull_request", Some(&over_seed))
        .await;

    // Then each is refused and PR 1 keeps its body
    for refused in [&created, &edited] {
        let error = &checked("pulls", StatusCode::UNPROCESSABLE_ENTITY, refused)["errors"][0];
        assert_eq!(
            [&error["resource"], &error["code"], &error["field"]],
            [&json!("Issue"), &json!("custom"), &json!("body")]
        );
    }
    assert_eq!(seeded_over.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(get(&alice, NUM, "pulls/get").await["body"], json!(at_limit));
    let all = get(&alice, &format!("{PULLS}?state=all"), "pulls/list").await;
    assert_eq!(all.as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn a_seeded_pull_request_takes_no_id_that_an_issue_holds() {
    // Given PR 1, whose issue holds one ID of the global sequence
    let server = fixture().entry(seeded("develop", false)).start().await;
    let issue_id = server
        .server
        .services()
        .store
        .view(|tx| {
            Ok(tx
                .table::<Issues>()
                .by_number(fixture::PUBLIC_REPO_ID, 1)
                .map(|i| i.id))
        })
        .unwrap()
        .unwrap();

    // When an admin seeds a second pull request with that ID as its pull request ID
    let mut taken = seeded("main", false);
    taken["id"] = json!(issue_id);
    let answer = server
        .admin(Method::POST, "pull_request", Some(&taken))
        .await;

    // Then the ID is refused as taken, as plan 4.7 says, and no second pull request exists
    assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    let alice = writer(&server);
    let all = get(&alice, &format!("{PULLS}?state=all"), "pulls/list").await;
    assert_eq!(all.as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn only_the_author_or_a_writer_edits_a_pull_request() {
    // Given PR 1 by alice and PR 2 by carol, who has no role on acme/public
    let mut by_carol = seeded("develop", false);
    by_carol["user"] = json!(fixture::CAROL);
    let server = fixture()
        .entry(seeded("main", false))
        .entry(by_carol)
        .start()
        .await;
    let carol = GoGithub::enterprise(&server).with_token(fixture::CAROL_TOKEN);
    // When
    let edit_other = carol
        .call_json(Method::PATCH, NUM, &json!({"title": "Taken over"}))
        .await;
    let edit_own = carol
        .call_json(
            Method::PATCH,
            "repos/acme/public/pulls/2",
            &json!({"title": "Mine"}),
        )
        .await;
    // Then
    assert_eq!(edit_other.status, StatusCode::FORBIDDEN);
    assert_eq!(
        get(&carol, NUM, "pulls/get").await["title"],
        "Feature against main"
    );
    assert_eq!(
        checked("pulls/update", StatusCode::OK, &edit_own)["title"],
        "Mine"
    );
    assert_eq!(
        edit(
            &writer(&server),
            "repos/acme/public/pulls/2",
            json!({"title": "Edited by a writer"})
        )
        .await["title"],
        "Edited by a writer"
    );
}

#[tokio::test]
async fn list_filters_pages_and_sorts_before_render() {
    // Given go-github v93 github/pulls.go:185, with the options from internal/versioning/change_projects.go:873-877.
    let server = fixture()
        .entry(seeded("main", false))
        .entry(seeded("develop", false))
        .start()
        .await;
    let client = writer(&server);
    server.clock.advance(60);
    edit(
        &client,
        NUM,
        json!({"title": "Changed", "body": "new text"}),
    )
    .await;
    let path =
        format!("{PULLS}?head=Acme%3Afeature&state=all&sort=updated&direction=desc&per_page=1");
    let first = client.get(&path).await;
    let second = client.get(&format!("{path}&page=2")).await;
    let pulls = checked("pulls/list", StatusCode::OK, &first);
    assert_eq!(pulls[0]["number"], 1);
    assert_eq!(pulls[0]["title"], "Changed");
    assert!(first.header("link").contains("rel=\"next\""));
    assert!(first.header("link").contains("head=Acme%3Afeature"));
    assert_eq!(
        checked("pulls/list", StatusCode::OK, &second)[0]["number"],
        2
    );
    assert!(second.header("link").contains("rel=\"prev\""));
    let answer = client
        .get(&format!(
            "{PULLS}?state=open&base=develop&head=acme%3Afeature&per_page=100"
        ))
        .await;
    assert_eq!(answer.json().as_array().unwrap().len(), 1);
    assert_eq!(answer.json()[0]["base"]["ref"], "develop");
    edit(&client, NUM, json!({"state": "closed"})).await;
    assert_eq!(client.get(PULLS).await.json().as_array().unwrap().len(), 1);
    assert_eq!(
        client
            .get(&format!("{PULLS}?state=closed&base=main"))
            .await
            .json()[0]["number"],
        1
    );
}

const FULL_ONLY: [&str; 12] = [
    "additions",
    "changed_files",
    "comments",
    "commits",
    "deletions",
    "maintainer_can_modify",
    "mergeable",
    "mergeable_state",
    "merged",
    "merged_by",
    "rebaseable",
    "review_comments",
];

fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .into_iter()
        .flat_map(|map| map.keys().map(String::as_str))
        .collect()
}

#[tokio::test]
async fn a_pull_request_list_entry_has_the_simple_form_and_a_read_the_full_form() {
    // Given an open pull request from feature into main
    let server = fixture().entry(seeded("main", false)).start().await;
    let client = writer(&server);
    // When it is read, listed and listed for its head commit
    let full = get(&client, NUM, "pulls/get").await;
    let sha = full["head"]["sha"].as_str().unwrap();
    let listed = get(&client, PULLS, "pulls/list").await;
    let for_commit = get(
        &client,
        &format!("repos/acme/public/commits/{sha}/pulls"),
        "repos/list-pull-requests-associated-with-commit",
    )
    .await;
    // Then the read has every field of GitHub's pull-request, and each list entry has the
    // fields of pull-request-simple, which leaves out the merge state and the diff counts
    let full_keys = keys(&full);
    assert!(
        FULL_ONLY.iter().all(|field| full_keys.contains(field)),
        "{full_keys:?}"
    );
    let simple: Vec<&str> = full_keys
        .into_iter()
        .filter(|field| !FULL_ONLY.contains(field))
        .collect();
    assert_eq!(keys(&listed[0]), simple);
    assert_eq!(keys(&for_commit[0]), simple);
}

#[tokio::test]
async fn pull_list_ignores_a_head_without_an_owner_separator() {
    let server = fixture().entry(seeded("main", false)).start().await;
    let client = writer(&server);
    let answer = client.get(&format!("{PULLS}?head=trunk")).await;
    let pulls = checked("pulls/list", StatusCode::OK, &answer);
    assert_eq!(pulls[0]["head"]["ref"], "feature");
}

#[tokio::test]
async fn pull_list_uses_open_for_an_unknown_state() {
    let server = fixture()
        .entry(seeded("main", false))
        .entry(seeded("develop", false))
        .start()
        .await;
    let client = writer(&server);
    edit(&client, NUM, json!({"state": "closed"})).await;
    let answer = client.get(&format!("{PULLS}?state=bogus")).await;
    let pulls = checked("pulls/list", StatusCode::OK, &answer);
    assert_eq!(pulls.as_array().unwrap().len(), 1);
    assert_eq!(pulls[0]["number"], 2);
}

#[tokio::test]
async fn pull_list_sorts_oldest_first_for_an_unknown_sort() {
    let server = fixture()
        .entry(seeded("main", false))
        .entry(seeded("develop", false))
        .start()
        .await;
    let client = writer(&server);
    let answer = client.get(&format!("{PULLS}?sort=bogus")).await;
    let pulls = checked("pulls/list", StatusCode::OK, &answer);
    assert_eq!(pulls[0]["number"], 1);
    assert_eq!(pulls[1]["number"], 2);
}

#[tokio::test]
async fn pull_list_sorts_newest_first_for_an_unknown_direction() {
    let server = fixture()
        .entry(seeded("main", false))
        .entry(seeded("develop", false))
        .start()
        .await;
    let client = writer(&server);
    for direction in ["bogus", "ASC", ""] {
        let answer = client
            .get(&format!("{PULLS}?sort=created&direction={direction}"))
            .await;
        let pulls = checked("pulls/list", StatusCode::OK, &answer);
        assert_eq!(pulls[0]["number"], 2);
        assert_eq!(pulls[1]["number"], 1);
    }
}

#[tokio::test]
async fn a_page_past_the_last_pull_request_commit_has_no_link_but_files_link_back() {
    // Given a pull request with two commits that each change one file
    let server = fixture().entry(json!({
        "kind": "repository", "id": 3100, "owner": "bob", "name": "public", "fork_of": "acme/public",
        "commits": [{"branch": "fork-work", "message": "first", "files": {"a.txt": "a\n"}},
                    {"branch": "fork-work", "message": "second", "files": {"b.txt": "b\n"}}]
    })).start().await;
    let client = writer(&server);
    let input = json!({"title": "Fork work", "head": "bob:fork-work", "base": "main"});
    checked(
        "pulls/create",
        StatusCode::CREATED,
        &client.post(PULLS, &input).await,
    );

    // When the commits and the files are read on the last page and past it
    let last = client
        .get(&format!("{NUM}/commits?per_page=1&page=2"))
        .await;
    let commits = client
        .get(&format!("{NUM}/commits?per_page=1&page=9"))
        .await;
    let files = client.get(&format!("{NUM}/files?per_page=1&page=9")).await;

    // Then the commit list past its end has no Link, as live cli/cli pull request 15149 at
    // per_page=1&page=9, and the file list links back as cli/cli pull request 15000 does
    // (gh api, 2026-11-24)
    assert!(last.header("link").contains("rel=\"first\""));
    assert_eq!(commits.status, StatusCode::OK);
    assert_eq!(commits.json(), json!([]));
    assert_eq!(commits.header("link"), "");
    assert_eq!(files.json(), json!([]));
    let rels: Vec<&str> = files
        .header("link")
        .split(", ")
        .map(|l| l.rsplit_once("; rel=").map_or("", |(_, r)| r))
        .collect();
    assert_eq!(rels, ["\"prev\"", "\"last\"", "\"first\""]);
}

#[tokio::test]
async fn fork_commits_and_files_preserve_head_and_base_identity() {
    // Given go-github v93 github/pulls.go:216,243,313,428,454.
    let server = fixture().entry(json!({
        "kind": "repository", "id": 3100, "owner": "bob", "name": "public", "fork_of": "acme/public",
        "commits": [{"branch": "fork-work", "message": "first change", "files": {"fork a.txt": "first\n"}},
                    {"branch": "fork-work", "message": "second change", "files": {"fork b.txt": "second\n"},
                     "author": {"name": "Alice", "email": "alice@example.com"}}]
    })).start().await;
    let client = writer(&server);
    let input = json!({"title": "Fork work", "body": "changes", "head": "bob:fork-work", "base": "main", "draft": true});
    let created = checked(
        "pulls/create",
        StatusCode::CREATED,
        &client.post(PULLS, &input).await,
    );
    let pull = get(&client, NUM, "pulls/get").await;
    let first_files = client.get(&format!("{NUM}/files?per_page=1")).await;
    let files = checked("pulls/list-files", StatusCode::OK, &first_files);
    let second = get(
        &client,
        &format!("{NUM}/files?page=2&per_page=1"),
        "pulls/list-files",
    )
    .await;
    let commits = get(
        &client,
        &format!("{NUM}/commits?per_page=1&page=2"),
        "pulls/list-commits",
    )
    .await;
    let sha = pull["head"]["sha"].as_str().unwrap();
    let associated = get(
        &client,
        &format!("repos/acme/public/commits/{sha}/pulls?per_page=100"),
        "repos/list-pull-requests-associated-with-commit",
    )
    .await;
    assert_eq!(created["url"], format!("{}/api/v3/{NUM}", server.base));
    assert_eq!(pull["base"]["repo"]["full_name"], "acme/public");
    assert_eq!(pull["head"]["repo"]["full_name"], "bob/public");
    assert_eq!(pull["draft"], true);
    assert_eq!(pull["commits"], 2);
    assert_eq!(pull["changed_files"], 2);
    assert_eq!(files[0]["filename"], "fork a.txt");
    assert!(files[0]["patch"].as_str().unwrap().contains("+first"));
    assert!(first_files.header("link").contains("rel=\"next\""));
    assert_eq!(second[0]["filename"], "fork b.txt");
    let contents_url = second[0]["contents_url"].as_str().unwrap();
    assert!(contents_url.contains("fork%20b.txt"));
    assert_eq!(commits[0]["sha"], sha);
    assert_eq!(commits[0]["commit"]["message"], "second change");
    assert_eq!(commits[0]["author"]["login"], "alice");
    assert_eq!(associated[0]["number"], 1);
    for invalid in [
        input,
        json!({"title": "Invalid", "head": "absent", "base": "main"}),
    ] {
        assert_eq!(
            client.post(PULLS, &invalid).await.status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}

#[expect(
    clippy::unwrap_used,
    reason = "a test helper fails loudly on a broken fixture"
)]
async fn tree_commit(client: &GoGithub, parent: &str, entries: &Value) -> String {
    let base = get(
        client,
        &format!("repos/acme/public/git/commits/{parent}"),
        "git/get-commit",
    )
    .await;
    let tree = client
        .post(
            "repos/acme/public/git/trees",
            &json!({"base_tree": base["tree"]["sha"], "tree": entries}),
        )
        .await;
    let tree = checked("git/create-tree", StatusCode::CREATED, &tree);
    let commit = client
        .post(
            "repos/acme/public/git/commits",
            &json!({"message": "change", "tree": tree["sha"], "parents": [parent]}),
        )
        .await;
    checked("git/create-commit", StatusCode::CREATED, &commit)["sha"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn branch(client: &GoGithub, name: &str, sha: &str) {
    let made = client
        .post(
            "repos/acme/public/git/refs",
            &json!({"ref": format!("refs/heads/{name}"), "sha": sha}),
        )
        .await;
    checked("git/create-ref", StatusCode::CREATED, &made);
}

#[expect(
    clippy::unwrap_used,
    reason = "a test helper fails loudly on a broken fixture"
)]
async fn pull_between(client: &GoGithub, before: &Value, after: &Value) -> String {
    let main = get(
        client,
        "repos/acme/public/git/ref/heads/main",
        "git/get-ref",
    )
    .await;
    let base = tree_commit(client, main["object"]["sha"].as_str().unwrap(), before).await;
    let head = tree_commit(client, &base, after).await;
    branch(client, "base", &base).await;
    branch(client, "topic", &head).await;
    let input = json!({"title": "Topic", "head": "topic", "base": "base"});
    checked(
        "pulls/create",
        StatusCode::CREATED,
        &client.post(PULLS, &input).await,
    );
    head
}

#[tokio::test]
async fn a_review_comment_on_a_path_with_a_change_of_entry_type_takes_the_entry_of_its_side() {
    // Given a pull request that makes the file link a symlink
    let server = fixture()
        .register(hubdouble_api_gitdata::register)
        .register(hubdouble_api_reviews::register)
        .start()
        .await;
    let client = writer(&server);
    let head = pull_between(
        &client,
        &json!([{"path": "link", "mode": "100644", "type": "blob", "content": "hello\n"}]),
        &json!([{"path": "link", "mode": "120000", "type": "blob", "content": "target"}]),
    )
    .await;
    // When line 1 of link is commented on the right side and on the left side
    let comment = |side: &str| json!({"body": "here", "commit_id": head, "path": "link", "line": 1, "side": side});
    let comments = format!("{NUM}/comments");
    let right = client.post(&comments, &comment("RIGHT")).await;
    let left = client.post(&comments, &comment("LEFT")).await;
    // Then the right comment anchors on the added symlink and the left one on the removed
    // file, the entries of the path that have that side
    let right = checked("pulls/create-review-comment", StatusCode::CREATED, &right);
    let left = checked("pulls/create-review-comment", StatusCode::CREATED, &left);
    assert_eq!(
        [&right["side"], &right["line"]],
        [&json!("RIGHT"), &json!(1)]
    );
    assert_eq!([&left["side"], &left["line"]], [&json!("LEFT"), &json!(1)]);
    assert!(
        right["diff_hunk"].as_str().unwrap().contains("+target"),
        "{right}"
    );
    assert!(
        left["diff_hunk"].as_str().unwrap().contains("-hello"),
        "{left}"
    );
}

#[tokio::test]
async fn a_position_comment_without_a_side_takes_the_entry_of_the_path_that_has_the_position() {
    // Given a pull request that makes the symlink link a binary file
    let server = fixture()
        .register(hubdouble_api_gitdata::register)
        .register(hubdouble_api_reviews::register)
        .start()
        .await;
    let client = writer(&server);
    let head = pull_between(
        &client,
        &json!([{"path": "link", "mode": "120000", "type": "blob", "content": "target"}]),
        &json!([{"path": "link", "mode": "100644", "type": "blob", "content": "\u{0}bin"}]),
    )
    .await;
    // When position 1 of link is commented on with no side
    let comment = json!({"body": "here", "commit_id": head, "path": "link", "position": 1});
    let created = client.post(&format!("{NUM}/comments"), &comment).await;
    // Then the comment anchors on line 1 of the removed symlink, as the position counts from
    // the first hunk of the path and the binary file has none
    let created = checked("pulls/create-review-comment", StatusCode::CREATED, &created);
    assert_eq!(
        [&created["side"], &created["line"], &created["position"]],
        [&json!("LEFT"), &json!(1), &json!(1)]
    );
    assert!(
        created["diff_hunk"].as_str().unwrap().contains("-target"),
        "{created}"
    );
}

#[tokio::test]
async fn a_position_comment_without_a_side_skips_a_first_entry_without_the_position() {
    // Given a pull request that makes the binary file link a symlink
    let server = fixture()
        .register(hubdouble_api_gitdata::register)
        .register(hubdouble_api_reviews::register)
        .start()
        .await;
    let client = writer(&server);
    let head = pull_between(
        &client,
        &json!([{"path": "link", "mode": "100644", "type": "blob", "content": "\u{0}bin"}]),
        &json!([{"path": "link", "mode": "120000", "type": "blob", "content": "target"}]),
    )
    .await;
    // When position 1 of link is commented on with no side
    let comment = json!({"body": "here", "commit_id": head, "path": "link", "position": 1});
    let created = client.post(&format!("{NUM}/comments"), &comment).await;
    // Then the comment anchors on line 1 of the added symlink, as the removed binary file
    // comes first and has no hunk
    let created = checked("pulls/create-review-comment", StatusCode::CREATED, &created);
    assert_eq!(
        [&created["side"], &created["line"], &created["position"]],
        [&json!("RIGHT"), &json!(1), &json!(1)]
    );
    assert!(
        created["diff_hunk"].as_str().unwrap().contains("+target"),
        "{created}"
    );
}

#[tokio::test]
async fn a_review_comment_keeps_its_hunk_from_the_header_through_the_commented_row() {
    // Given a pull request that changes lines 2 and 15 of a file of 20 numbered lines, so the
    // patch of the file has two hunks
    let server = fixture()
        .register(hubdouble_api_gitdata::register)
        .register(hubdouble_api_reviews::register)
        .start()
        .await;
    let client = writer(&server);
    let before: Vec<String> = (1..=20).map(|n| n.to_string()).collect();
    let mut after = before.clone();
    after[1] = "two".to_owned();
    after[14] = "fifteen".to_owned();
    let file = |rows: &[String]| json!([{"path": "f", "mode": "100644", "type": "blob", "content": rows.join("\n") + "\n"}]);
    let head = pull_between(&client, &file(&before), &file(&after)).await;
    // When line 16 is commented on, the comment gets a reply and the file is commented on
    let comments = format!("{NUM}/comments");
    let line = json!({"body": "here", "commit_id": head, "path": "f", "line": 16, "side": "RIGHT"});
    let line = client.post(&comments, &line).await;
    let line = checked("pulls/create-review-comment", StatusCode::CREATED, &line);
    let reply = client
        .post(
            &format!("{comments}/{}/replies", line["id"]),
            &json!({"body": "yes"}),
        )
        .await;
    let file = json!({"body": "all", "commit_id": head, "path": "f", "subject_type": "file"});
    let file = client.post(&comments, &file).await;
    // Then the comment and its reply keep the second hunk from its header through line 16
    // with no newline at the end, as GitHub's diff_hunk, and the file comment keeps none
    let hunk = "@@ -12,7 +12,7 @@\n 12\n 13\n 14\n-15\n+fifteen\n 16";
    assert_eq!(line["diff_hunk"], hunk);
    let reply = checked(
        "pulls/create-reply-for-review-comment",
        StatusCode::CREATED,
        &reply,
    );
    assert_eq!(reply["diff_hunk"], hunk);
    let file = checked("pulls/create-review-comment", StatusCode::CREATED, &file);
    assert_eq!(file["diff_hunk"], "");
}

#[tokio::test]
async fn a_change_of_entry_type_counts_its_path_once_as_a_changed_file() {
    // Given a pull request that makes the file link a symlink
    let server = fixture()
        .register(hubdouble_api_gitdata::register)
        .start()
        .await;
    let client = writer(&server);
    pull_between(
        &client,
        &json!([{"path": "link", "mode": "100644", "type": "blob", "content": "hello\n"}]),
        &json!([{"path": "link", "mode": "120000", "type": "blob", "content": "target"}]),
    )
    .await;
    // When it is read through REST, its files and GraphQL
    let pull = get(&client, NUM, "pulls/get").await;
    let files = get(&client, &format!("{NUM}/files"), "pulls/list-files").await;
    let query = "query($id: ID!) { node(id: $id) { ... on PullRequest { changedFiles } } }";
    let graph = Graphql::new(client.clone())
        .query(query, &json!({"id": pull["node_id"]}))
        .await
        .json();
    // Then the path counts once while its removal and addition are two entries whose lines
    // add up, as live synshop/ShopIdentifyer pull request 195 gives a type change
    let statuses: Vec<&Value> = files
        .as_array()
        .unwrap()
        .iter()
        .map(|f| &f["status"])
        .collect();
    assert_eq!(statuses, [&json!("removed"), &json!("added")]);
    assert_eq!(
        [
            &pull["changed_files"],
            &pull["additions"],
            &pull["deletions"]
        ],
        [&json!(1), &json!(1), &json!(1)]
    );
    assert_eq!(graph["data"]["node"]["changedFiles"], 1, "{graph}");
}

#[tokio::test]
async fn a_modified_submodule_in_pull_request_files_has_no_blob_or_raw_link() {
    // Given a pull request that moves the submodule vendor/lib to another commit
    let server = fixture()
        .register(hubdouble_api_gitdata::register)
        .start()
        .await;
    let client = writer(&server);
    let module =
        |sha: &str| json!([{"path": "vendor/lib", "mode": "160000", "type": "commit", "sha": sha}]);
    let head = pull_between(
        &client,
        &module("ce2ed84d6f16fc1919fd6bc32be4fd65b25ae6eb"),
        &module("b56c4c54483e64aea6146c0bdda085bae6545a1e"),
    )
    .await;
    // When its files are read
    let files = get(&client, &format!("{NUM}/files"), "pulls/list-files").await;
    // Then the submodule entry has no blob or raw link and keeps its contents link, as live
    // hillerlab/TOGA2 commit 52590902 gives a modified submodule
    let file = &files[0];
    assert_eq!(file["status"], "modified");
    assert_eq!([&file["blob_url"], &file["raw_url"]], [&Value::Null; 2]);
    let contents = file["contents_url"].as_str().unwrap();
    assert!(
        contents.ends_with(&format!(
            "/repos/acme/public/contents/vendor%2Flib?ref={head}"
        )),
        "{contents}"
    );
}

#[tokio::test]
async fn a_nested_path_is_one_escaped_segment_in_the_links_of_a_pull_request_file() {
    // Given a pull request that adds docs/guide.md
    let server = fixture()
        .register(hubdouble_api_gitdata::register)
        .start()
        .await;
    let client = writer(&server);
    let head = pull_between(
        &client,
        &json!([{"path": "keep.txt", "mode": "100644", "type": "blob", "content": "k\n"}]),
        &json!([{"path": "docs/guide.md", "mode": "100644", "type": "blob", "content": "g\n"}]),
    )
    .await;
    // When its files are read
    let files = get(&client, &format!("{NUM}/files"), "pulls/list-files").await;
    // Then each link writes the path with %2F for its slash, as live hillerlab/TOGA2 and
    // synshop/ShopIdentifyer entries do
    let file = &files[0];
    assert_eq!(file["filename"], "docs/guide.md");
    let tails = [
        (
            "blob_url",
            format!("/acme/public/blob/{head}/docs%2Fguide.md"),
        ),
        (
            "raw_url",
            format!("/acme/public/raw/{head}/docs%2Fguide.md"),
        ),
        (
            "contents_url",
            format!("/repos/acme/public/contents/docs%2Fguide.md?ref={head}"),
        ),
    ];
    for (key, tail) in tails {
        let link = file[key].as_str().unwrap();
        assert!(link.ends_with(&tail), "{link} {tail}");
    }
}

#[tokio::test]
async fn access_checks_precede_all_pull_handlers() {
    // Given an installation token without pull-request access and a private repository outside its selection.
    let server = fixture().entry(seeded("main", false)).start().await;
    let store = &server.server.services().store;
    store
        .update(|tx| {
            for (token, permissions) in [
                (
                    INSTALLATION_TOKEN,
                    BTreeMap::from([("metadata".into(), Access::Read)]),
                ),
                (
                    CONTENTS_TOKEN,
                    BTreeMap::from([("contents".into(), Access::Read)]),
                ),
            ] {
                let id = tx.next_id();
                tx.table_mut::<Tokens>().insert(Token {
                    id,
                    token: token.into(),
                    kind: TokenKind::Installation,
                    app_id: Some(fixture::APP_ID),
                    installation_id: Some(fixture::INSTALLATION_ID),
                    user_id: None,
                    repo_ids: Some(vec![fixture::PUBLIC_REPO_ID]),
                    permissions,
                    scopes: vec![],
                    expires_at: None,
                    revoked: false,
                    owner_seeded: false,
                    created_at: server.clock.now(),
                })?;
            }
            Ok(())
        })
        .unwrap();
    let client = GoGithub::new(&server).with_token(INSTALLATION_TOKEN);
    for (method, path, grant) in [
        (Method::GET, "pulls", "pull_requests=read"),
        (Method::POST, "pulls", "pull_requests=write"),
        (Method::GET, "pulls/1", "pull_requests=read; contents=read"),
        (Method::PATCH, "pulls/1", "pull_requests=write"),
        (Method::GET, "pulls/1/files", "pull_requests=read"),
        (Method::GET, "pulls/1/commits", "pull_requests=read"),
        (Method::GET, "commits/feature/pulls", "pull_requests=read"),
        (Method::PUT, "pulls/1/merge", "contents=write"),
    ] {
        let denied = client
            .call(method.clone(), &format!("repos/acme/public/{path}"))
            .await;
        let hidden = client
            .call(method, &format!("repos/acme/private/{path}"))
            .await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(denied.header("x-accepted-github-permissions"), grant);
        assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{path}");
    }
    let contents = GoGithub::new(&server).with_token(CONTENTS_TOKEN);
    let answer = get(&contents, NUM, "pulls/get").await;
    assert_eq!(answer["number"], 1);
    assert_eq!(contents.get(PULLS).await.status, StatusCode::FORBIDDEN);
}

async fn hooks(server: &TestServer, actions: &[&str]) -> Vec<Value> {
    assert_eq!(
        server.admin(Method::POST, "hooks/drain", None).await.status,
        StatusCode::NO_CONTENT
    );
    let mut seen = vec![];
    for delivery in server.receiver.received().await {
        if delivery.header("x-github-event") == "pull_request" {
            let payload = delivery.json();
            let action = payload["action"]
                .as_str()
                .unwrap_or_else(|| panic!("missing action"));
            assert!(delivery.signed_with(fixture::WEBHOOK_SECRET));
            validate::webhook_payload("pull_request", Some(action), &payload)
                .unwrap_or_else(|errors| panic!("{action}: {errors:?}"));
            assert_eq!(payload["installation"]["id"], fixture::INSTALLATION_ID);
            assert_eq!(payload["sender"]["login"], "alice");
            seen.push(payload);
        }
    }
    assert_eq!(seen.len(), actions.len());
    actions
        .iter()
        .map(|action| {
            let Some(i) = seen.iter().position(|p| p["action"] == *action) else {
                panic!("missing {action}")
            };
            seen.swap_remove(i)
        })
        .collect()
}

#[tokio::test]
async fn rest_merge_validates_options_and_preserves_history() {
    // Given go-github v93 github/pulls.go:554, with the SHA guard and merge method.
    let server = fixture()
        .entry(seeded("main", false))
        .register(stand_in_git)
        .start()
        .await;
    let client = writer(&server);
    let path = format!("{NUM}/merge");
    let before = client.get(NUM).await.json();
    // When
    let unsupported = client
        .call_json(Method::PUT, &path, &json!({"merge_method": "fast-forward"}))
        .await;
    let stale = client
        .call_json(Method::PUT, &path, &json!({"sha": before["base"]["sha"]}))
        .await;
    server.clock.advance(120);
    let merged = checked("pulls/merge", StatusCode::OK, &client.call_json(Method::PUT, &path, &json!({
        "sha": before["head"]["sha"], "merge_method": "merge", "commit_title": "Join feature", "commit_message": "A second paragraph"
    })).await);
    // Then
    assert_eq!(unsupported.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(stale.status, StatusCode::CONFLICT);
    assert_eq!(merged["merged"], true);
    let pull = get(&client, NUM, "pulls/get").await;
    assert_eq!(pull["state"], "closed");
    assert_eq!(pull["merged"], true);
    assert_eq!(pull["merged_at"], json!(server.clock.now()));
    assert_eq!(pull["merge_commit_sha"], merged["sha"]);
    assert_eq!(pull["merged_by"]["login"], "alice");
    let reopen = client
        .call_json(Method::PATCH, NUM, &json!({"state": "open"}))
        .await;
    assert_eq!(reopen.status, StatusCode::UNPROCESSABLE_ENTITY);
    let error = &reopen.json()["errors"][0];
    assert_eq!(
        (&error["resource"], &error["field"], &error["code"]),
        (&json!("PullRequest"), &json!("state"), &json!("custom"))
    );
    let graph = Graphql::new(client.clone())
        .query(
            "query($id:ID!) {node(id:$id) {... on PullRequest {state mergedAt mergeCommit {oid}}}}",
            &json!({"id": pull["node_id"]}),
        )
        .await
        .json();
    assert_eq!(
        graph["data"]["node"],
        json!({
            "state": "MERGED", "mergedAt": pull["merged_at"], "mergeCommit": {"oid": merged["sha"]},
        })
    );
    assert_eq!(
        client.get(&format!("{NUM}/commits")).await.json()[0]["sha"],
        before["head"]["sha"]
    );
    let payloads = hooks(&server, &["closed"]).await;
    assert_eq!(payloads[0]["pull_request"]["merged"], true);
    let sha = before["head"]["sha"].as_str().unwrap();
    assert_eq!(
        client
            .get(&format!("repos/acme/public/commits/{sha}/pulls"))
            .await
            .json()[0]["number"],
        1
    );
}

#[tokio::test]
async fn ref_updates_synchronize_and_merge_in_the_same_store_transaction() {
    // Given a pull request with a head on a fork.
    let server = fixture().entry(json!({
        "kind": "repository", "id": 3100, "owner": "bob", "name": "public", "fork_of": "acme/public",
        "commits": [{"branch": "fork-work", "message": "head", "files": {"fork.txt": "head\n"}}]
    })).start().await;
    let client = writer(&server);
    let input = json!({"head":"bob:fork-work", "base":"main", "title":"Fork head"});
    let created = client.post(PULLS, &input).await;
    assert_eq!(created.status, StatusCode::CREATED);
    let created = created.json();
    let old = created["head"]["sha"].as_str().unwrap().parse().unwrap();
    let services = server.server.services();
    server.clock.advance(2);
    let sig = Signature::seed();
    // When
    let new = services
        .store
        .update(|tx| {
            Ok(services.git.commit(
                tx,
                3100,
                fixture::ALICE_ID,
                "fork-work",
                Some(old),
                &[FileChange::Write {
                    path: "other.txt".into(),
                    data: Arc::from(&b"more\n"[..]),
                    mode: EntryMode::File,
                }],
                "update fork",
                &sig,
                &sig,
                false,
            )?)
        })
        .unwrap();
    let open = client.settled_pull(NUM).await;
    services
        .store
        .update(|tx| {
            Ok(services.git.merge(
                tx,
                fixture::PUBLIC_REPO_ID,
                fixture::ALICE_ID,
                "main",
                &new.to_string(),
                "merge fork",
            )?)
        })
        .unwrap();
    // Then
    assert_eq!(open["head"]["sha"], json!(new));
    assert_eq!(open["mergeable"], true);
    let closed = client.get(NUM).await.json();
    assert_eq!(closed["base"]["sha"], open["base"]["sha"]);
    assert_eq!(closed["merged"], true);
    let payloads = hooks(&server, &["opened", "synchronize", "closed"]).await;
    assert_eq!(payloads[1]["before"], json!(old));
    assert_eq!(payloads[1]["after"], json!(new));
    assert_eq!(payloads[1]["pull_request"]["head"]["sha"], json!(new));
}

fn stand_in_repo(r: &mut Registrar<'_>) {
    r.gql.object::<Repo>("Repository");
    r.gql.field("Repository", "nameWithOwner", |cx, obj, _| {
        let repo = obj.get::<Repo>()?;
        let owner = cx
            .tx
            .table::<hubdouble_store::Accounts>()
            .get(repo.owner_id)
            .ok_or_else(|| GqlError::new(ErrorType::NotFound, "No owner"))?;
        Ok(Resolved::Leaf(json!(format!(
            "{}/{}",
            owner.login, repo.name
        ))))
    });
}

fn stand_in_git(r: &mut Registrar<'_>) {
    r.gql.object_resolved::<CommitNode>("Commit");
    r.gql.object_resolved::<RefNode>("Ref");
    r.gql.field("Commit", "oid", |_, obj, _| {
        Ok(Resolved::Leaf(json!(obj.get::<CommitNode>()?.id)))
    });
    r.gql.field("Repository", "ref", resolve_ref);
}

fn resolve_ref(cx: &Ctx<'_>, obj: &Obj, args: &Args) -> Result<Resolved, GqlError> {
    let repo_id = obj.get::<Repo>()?.id;
    let name = args
        .get::<String>("qualifiedName")?
        .ok_or_else(ApiError::not_found)?;
    let target = cx
        .git
        .resolve_ref(cx.tx, repo_id, &name)
        .map_err(hubdouble_model::ApiError::from)?;
    Ok(Resolved::Object {
        type_name: "Ref",
        value: Arc::new(RefNode {
            repo_id,
            name,
            prefix: "refs/heads/".to_owned(),
            target,
        }),
    })
}

fn stand_in_ref_target(r: &mut Registrar<'_>) {
    r.gql.field("Ref", "name", |_, obj, _| {
        let r = obj.get::<RefNode>()?;
        Ok(Resolved::Leaf(json!(r.name.strip_prefix(&r.prefix))))
    });
    r.gql.field("Ref", "target", |cx, obj, _| {
        let r = obj.get::<RefNode>()?;
        let object = cx
            .git
            .object(cx.tx, r.repo_id, r.target)
            .map_err(ApiError::from)?;
        let hubdouble_git::ObjectData::Commit(commit) = object.data else {
            return Err(GqlError::new(ErrorType::Internal, "not a commit"));
        };
        Ok(Resolved::Object {
            type_name: "Commit",
            value: Arc::new(CommitNode {
                repo_id: r.repo_id,
                id: r.target,
                commit,
            }),
        })
    });
}

#[tokio::test]
async fn base_ref_follows_the_base_branch_tip_and_is_null_once_the_branch_is_gone() {
    // Given pull request 1 into main and pull request 2 into develop
    let server = fixture()
        .entry(seeded("main", false))
        .entry(seeded("develop", false))
        .register(standins::query_repository)
        .register(stand_in_repo)
        .register(stand_in_git)
        .register(stand_in_ref_target)
        .start()
        .await;
    let services = server.server.services();
    let old = services
        .store
        .view(|tx| {
            Ok(services
                .git
                .resolve_ref(tx, fixture::PUBLIC_REPO_ID, "refs/heads/main")?)
        })
        .unwrap();
    let sig = Signature::seed();
    // When main moves and develop is deleted
    let tip = services
        .store
        .update(|tx| {
            let tip = services.git.commit(
                tx,
                fixture::PUBLIC_REPO_ID,
                fixture::ALICE_ID,
                "main",
                Some(old),
                &[FileChange::Write {
                    path: "later.txt".into(),
                    data: Arc::from(&b"later\n"[..]),
                    mode: EntryMode::File,
                }],
                "move main",
                &sig,
                &sig,
                false,
            )?;
            let develop =
                services
                    .git
                    .resolve_ref(tx, fixture::PUBLIC_REPO_ID, "refs/heads/develop")?;
            services.git.update_ref(
                tx,
                fixture::PUBLIC_REPO_ID,
                fixture::ALICE_ID,
                "refs/heads/develop",
                Some(develop),
                None,
                false,
            )?;
            Ok(tip)
        })
        .unwrap();
    let answer = Graphql::new(writer(&server))
        .query(
            r#"{ repository(owner:"acme", name:"public") {
                a: pullRequest(number:1) { baseRef { name target { oid } } }
                b: pullRequest(number:2) { baseRef { name } } }}"#,
            &json!({}),
        )
        .await
        .json();
    // Then
    assert!(answer.get("errors").is_none(), "{answer}");
    let repo = &answer["data"]["repository"];
    assert_ne!(tip, old);
    assert_eq!(
        repo["a"]["baseRef"],
        json!({"name": "main", "target": {"oid": tip}})
    );
    assert_eq!(repo["b"]["baseRef"], Value::Null);
}

fn approve(server: &TestServer, sha: &str) -> Result<(), ApiError> {
    let now = server.clock.now();
    let store = &server.server.services().store;
    store.update(|tx| {
        let issues = tx.table::<Issues>();
        let issue = issues
            .by_number(fixture::PUBLIC_REPO_ID, 1)
            .ok_or_else(ApiError::not_found)?;
        let issue_id = issue.id;
        let id = tx.next_id();
        tx.table_mut::<Reviews>().insert(Review {
            id,
            node_id: node_id::entity(node_id::REVIEW, id),
            repo_id: fixture::PUBLIC_REPO_ID,
            issue_id,
            user_id: fixture::BOB_ID,
            state: ReviewState::Approved,
            body: String::new(),
            commit_id: Some(sha.to_owned()),
            submitted_at: Some(now),
            created_at: now,
            last_edited_at: None,
        })?;
        Ok(())
    })
}

#[tokio::test]
async fn graphql_links_nodes_refs_commits_reviews_and_draft_transitions() {
    // Given an open draft and a closed pull request with the same head and a different base.
    let server = fixture()
        .entry(seeded("main", true))
        .entry(seeded("develop", false))
        .register(standins::query_repository)
        .register(stand_in_repo)
        .register(stand_in_git)
        .start()
        .await;
    let client = writer(&server);
    let draft = client.get(NUM).await.json();
    let id = json!({"id": draft["node_id"]});
    let graph = Graphql::new(client.clone());
    let other = Graphql::new(GoGithub::new(&server).with_token(fixture::BOB_TOKEN));
    // When
    let denied = other.query(READY, &id).await.json();
    assert_eq!(denied["errors"][0]["type"], "FORBIDDEN");
    assert_eq!(client.get(NUM).await.json()["draft"], true);
    let found = graph.query(PULL_OF_NODE, &id).await.json();
    let expected_node = json!({"number":1,"repository":{"nameWithOwner":"acme/public"}});
    assert_eq!(found["data"]["node"], expected_node);
    let ready = graph.query(READY, &id).await.json();
    assert_eq!(
        ready["data"]["markPullRequestReadyForReview"]["pullRequest"]["isDraft"],
        false
    );
    let again = graph.query("mutation($id: ID!) {convertPullRequestToDraft(input: {pullRequestId: $id}) {pullRequest {isDraft}}}", &id).await.json();
    assert!(again.get("errors").is_none(), "{again}");
    let second = format!("{PULLS}/2");
    edit(&client, &second, json!({"state":"closed"})).await;
    approve(&server, draft["head"]["sha"].as_str().unwrap()).unwrap();
    let queried = graph.query(r#"{ repository(owner:"acme", name:"public") {
        pullRequest(number:1) { state mergeable baseRefName baseRefOid headRefOid headRefName
            baseRepository {nameWithOwner} headRepository {nameWithOwner}
            title body url updatedAt mergedAt mergeCommit {oid} reviewDecision commits(last:1) {nodes {commit {oid}}} }
        all: ref(qualifiedName:"refs/heads/feature") { associatedPullRequests(first:2) {nodes {number reviewDecision}} }
        open: ref(qualifiedName:"refs/heads/feature") { associatedPullRequests(first:1, states:[OPEN], orderBy:{field:UPDATED_AT,direction:DESC}) {nodes {number url}} }
    }}"#, &json!({})).await.json();
    // Then
    assert!(queried.get("errors").is_none(), "{queried}");
    let repo = &queried["data"]["repository"];
    let pull = &repo["pullRequest"];
    let expected = json!({"state": "OPEN", "mergeable": "MERGEABLE", "baseRefName": "main",
        "baseRefOid": draft["base"]["sha"], "headRefOid": draft["head"]["sha"], "headRefName": "feature",
        "baseRepository": {"nameWithOwner": "acme/public"}, "headRepository": {"nameWithOwner": "acme/public"},
        "title": "Feature against main", "body": "original", "url": draft["html_url"],
        "updatedAt": draft["updated_at"], "mergedAt": null, "mergeCommit": null, "reviewDecision": null,
        "commits": {"nodes": [{"commit": {"oid": draft["head"]["sha"]}}]}});
    assert_eq!(*pull, expected);
    assert_eq!(
        repo["open"]["associatedPullRequests"]["nodes"][0]["number"],
        1
    );
    assert_eq!(
        repo["all"]["associatedPullRequests"]["nodes"][0]["reviewDecision"],
        Value::Null
    );
    edit(
        &client,
        &second,
        json!({"state":"open", "body": "reopened"}),
    )
    .await;
    let payloads = hooks(
        &server,
        &[
            "ready_for_review",
            "converted_to_draft",
            "closed",
            "edited",
            "reopened",
        ],
    )
    .await;
    assert_eq!(payloads[3]["changes"]["body"]["from"], "original");
}

#[tokio::test]
async fn a_merge_into_the_default_branch_closes_the_issues_the_pull_request_links() {
    // Given PR 1 into main and PR 2 into develop, issue 3 named by PR 1's closing keyword, issue 4 linked to PR 1 by hand, and issue 5 named by PR 2's closing keyword
    let server = TestServer::builder()
        .fixture()
        .frame(hubdouble_api::register_all)
        .entry(seeded("main", false))
        .entry(seeded("develop", false))
        .start()
        .await;
    let client = writer(&server);
    for title in ["keyword", "by hand", "other branch"] {
        let opened = client
            .post("repos/acme/public/issues", &json!({"title": title}))
            .await;
        checked("issues/create", StatusCode::CREATED, &opened);
    }
    edit(&client, NUM, json!({"body": "Fixes #3"})).await;
    edit(
        &client,
        "repos/acme/public/pulls/2",
        json!({"body": "Fixes #5"}),
    )
    .await;
    let link = json!({"repository": "acme/public", "issue_number": 4, "pull_number": 1});
    let linked = server.admin(Method::POST, "issue_link", Some(&link)).await;
    assert_eq!(linked.status, StatusCode::CREATED);
    server.admin(Method::POST, "hooks/drain", None).await;
    server.receiver.received().await;
    server.clock.advance(60);
    // When both pull requests merge
    for number in [2, 1] {
        let path = format!("{PULLS}/{number}/merge");
        let merged = client
            .call_json(Method::PUT, &path, &json!({"merge_method": "merge"}))
            .await;
        checked("pulls/merge", StatusCode::OK, &merged);
    }
    // Then the issues PR 1 links are closed as completed by the merger, and issue 5 stays open
    for number in [3, 4] {
        let issue = get(
            &client,
            &format!("repos/acme/public/issues/{number}"),
            "issues/get",
        )
        .await;
        assert_eq!(issue["state"], "closed");
        assert_eq!(issue["state_reason"], "completed");
        assert_eq!(issue["closed_at"], json!(server.clock.now()));
        assert_eq!(issue["closed_by"]["login"], "alice");
    }
    let other = get(&client, "repos/acme/public/issues/5", "issues/get").await;
    assert_eq!(other["state"], "open");
    // Then each closed issue sends issues.closed
    assert_eq!(
        server.admin(Method::POST, "hooks/drain", None).await.status,
        StatusCode::NO_CONTENT
    );
    let mut closed: Vec<_> = server
        .receiver
        .received()
        .await
        .into_iter()
        .filter(|d| d.header("x-github-event") == "issues")
        .map(|d| {
            let payload = d.json();
            validate::webhook_payload("issues", Some("closed"), &payload)
                .unwrap_or_else(|errors| panic!("issues.closed: {errors:?}"));
            (
                payload["action"].clone(),
                payload["issue"]["number"].clone(),
            )
        })
        .collect();
    closed.sort_by_key(|(_, number)| number.as_i64());
    assert_eq!(
        closed,
        [(json!("closed"), json!(3)), (json!("closed"), json!(4))]
    );
}
