#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails loudly on a broken fixture"
)]

use std::collections::BTreeMap;

use http::{Method, StatusCode};
use hubdouble_git::{EntryMode, FileChange, ObjectData, ObjectId, ObjectKind, Signature, Tag};
use hubdouble_model::{
    Access, Clock, Enforcement, Ruleset, RulesetSource, RulesetTarget, Timestamp, Token, TokenKind,
    node_id,
};
use hubdouble_store::{Installations, Repos, Rulesets, Tokens};
use hubdouble_testkit::fixture::{
    ALICE_ID, ALICE_TOKEN, APP_ID, BOB, BOB_ID, BOB_TOKEN, CAROL_TOKEN, INSTALLATION_ID, ORG_ID,
    PUBLIC_REPO_ID,
};
use hubdouble_testkit::{Answer, GoGithub, Graphql, TestServer, contents_path, path_escape};
use serde_json::{Value, json};

const SHA_ACCEPT: &str = "application/vnd.github.v3.sha";
const RAW_ACCEPT: &str = "application/vnd.github.v3.raw";
const ZERO_OID: &str = "0000000000000000000000000000000000000000";
const APP_TOKEN: &str = "ghs_fixture_gitdata_contents_write";

async fn server() -> TestServer {
    TestServer::builder()
        .fixture()
        .register(hubdouble_api_gitdata::register)
        .start()
        .await
}

async fn graphql_server() -> TestServer {
    TestServer::builder()
        .fixture()
        .register(hubdouble_api_gitdata::register)
        .register(hubdouble_api_repos::register)
        .start()
        .await
}

fn alice(s: &TestServer) -> GoGithub {
    GoGithub::new(s).with_token(ALICE_TOKEN)
}

fn valid(operation_id: &str, a: &Answer) -> Value {
    serde_json::from_slice(&a.body)
        .unwrap_or_else(|e| panic!("{operation_id} {}: not JSON: {e}", a.status))
}

fn rev(s: &TestServer, repo: i64, name: &str) -> ObjectId {
    let services = s.server.services();
    services
        .store
        .view(|tx| Ok(services.git.resolve_ref(tx, repo, name)?))
        .unwrap()
}

fn head(s: &TestServer, name: &str) -> ObjectId {
    rev(s, PUBLIC_REPO_ID, name)
}

fn at(s: &TestServer, expr: &str) -> hubdouble_git::Object {
    let services = s.server.services();
    services
        .store
        .view(|tx| Ok(services.git.expression(tx, PUBLIC_REPO_ID, expr)?))
        .unwrap()
}

async fn get_with(client: &GoGithub, path: &str, headers: &[(&'static str, &str)]) -> Answer {
    let mut set = http::HeaderMap::new();
    for &(name, value) in headers {
        set.insert(
            http::HeaderName::from_static(name),
            http::HeaderValue::from_str(value).unwrap(),
        );
    }
    client.call_headers(Method::GET, path, set).await
}

fn commit_on(s: &TestServer, repo: i64, sender: i64, branch: &str, path: &str) -> ObjectId {
    commit_as(
        s,
        (repo, sender),
        branch,
        path,
        [Signature::seed(), Signature::seed()],
    )
}

fn commit_as(
    s: &TestServer,
    (repo, sender): (i64, i64),
    branch: &str,
    path: &str,
    [author, committer]: [Signature; 2],
) -> ObjectId {
    let services = s.server.services();
    let git = &services.git;
    services
        .store
        .update(|tx| {
            let name = format!("refs/heads/{branch}");
            let parent = if let Ok(id) = git.resolve_ref(tx, repo, &name) {
                id
            } else {
                let main = git.resolve_ref(tx, repo, "refs/heads/main")?;
                git.update_ref(tx, repo, sender, &name, None, Some(main), false)?;
                main
            };
            let change = FileChange::Write {
                path: path.to_owned(),
                data: format!("{branch}\n").into_bytes().into(),
                mode: EntryMode::File,
            };
            Ok(git.commit(
                tx,
                repo,
                sender,
                branch,
                Some(parent),
                &[change],
                &format!("write {path}"),
                &author,
                &committer,
                false,
            )?)
        })
        .unwrap()
}

fn person(name: &str, email: &str, time: &str) -> Signature {
    Signature {
        name: name.to_owned(),
        email: email.to_owned(),
        time: Timestamp::parse(time).unwrap(),
        offset_minutes: 0,
    }
}

#[tokio::test]
async fn the_commit_list_filters_by_committer_date_and_by_author_or_committer() {
    // Given three commits on dated, committed at 2026-11-18T17:16:26Z, :27Z and :28Z, and a
    // clock at 2026-11-24T12:00:00Z
    let s = server().await;
    s.clock
        .set(Timestamp::parse("2026-11-24T12:00:00Z").unwrap());
    let client = alice(&s);
    let at = |second: u8| format!("2026-11-18T17:16:{second}Z");
    let alice_at = |second| person("Alice", "alice@example.com", &at(second));
    let first = commit_as(
        &s,
        (PUBLIC_REPO_ID, ALICE_ID),
        "dated",
        "one.txt",
        [alice_at(10), person("Carol", "carol@example.org", &at(26))],
    );
    let second = commit_as(
        &s,
        (PUBLIC_REPO_ID, ALICE_ID),
        "dated",
        "two.txt",
        [
            person("Bob", "1002+bob@users.noreply.github.com", &at(10)),
            alice_at(27),
        ],
    );
    let third = commit_as(
        &s,
        (PUBLIC_REPO_ID, ALICE_ID),
        "dated",
        "three.txt",
        [
            person("Nobody", "nobody@example.org", &at(10)),
            alice_at(28),
        ],
    );
    let [first, second, third] = [first, second, third].map(|c| c.to_string());
    let list = "repos/acme/public/commits?sha=dated&since=2026-11-18T00:00:00Z";

    // When the list reads each since, until, author and committer that live cli/cli read,
    // 2026-11-24
    for (query, expected) in [
        ("", vec![&third, &second, &first]),
        ("&since=2026-11-18T17:16:27Z", vec![&third, &second]),
        (
            "&since=2026-11-18T17:16:26.5Z",
            vec![&third, &second, &first],
        ),
        ("&since=2026-11-18%2017:16:27", vec![&third, &second]),
        (
            "&since=18%20Nov%202026%2009:16:27%20PST",
            vec![&third, &second],
        ),
        ("&until=2026-11-18T17:16:27Z", vec![&second, &first]),
        ("&until=2026-11-18T17:16:27.9Z", vec![&second, &first]),
        ("&until=", vec![&third, &second, &first]),
        ("&author=alice", vec![&first]),
        ("&author=ALICE", vec![&first]),
        ("&author=bob", vec![&second]),
        ("&author=1002%2Bbob@users.noreply.github.com", vec![&second]),
        ("&author=ALICE@EXAMPLE.COM", vec![&first]),
        ("&author=nobody@example.org", vec![&third]),
        ("&author=Nobody", vec![]),
        ("&author=absent", vec![]),
        ("&author=", vec![]),
        ("&committer=alice", vec![&third, &second]),
        ("&committer=carol@example.org", vec![&first]),
        ("&until=1969-11-18T17:16:27Z", vec![&second, &first]),
        ("&until=2100-11-18T10:00:00%2B17:16", vec![]),
        (
            "&until=2100-11-18T10:00:00%2B17:17",
            vec![&third, &second, &first],
        ),
        ("&until=2100-12-20T00:00:00Z", vec![]),
    ] {
        let answer = client.get(&format!("{list}{query}")).await;

        // Then GitHub keeps the commits it names, newest first
        assert_eq!(answer.status, StatusCode::OK, "{query}");
        let listed = shas("repos/list-commits", &answer);
        assert_eq!(listed.iter().collect::<Vec<_>>(), expected, "{query}");
    }

    // When the list reads a since with a year that Git does not read
    for (since, expected) in [
        ("2100-11-18T17:16:27Z", vec![&third, &second]),
        ("10000-11-18T17:16:28Z", vec![&third]),
    ] {
        let answer = client
            .get(&format!(
                "repos/acme/public/commits?sha=dated&since={since}"
            ))
            .await;

        // Then Git keeps the month, day and time on the clock's year
        let listed = shas("repos/list-commits", &answer);
        assert_eq!(listed.iter().collect::<Vec<_>>(), expected, "{since}");
    }

    // When the list reads a since or until that Ruby's DateTime.parse cannot read
    for query in [
        "since=garbage",
        "until=1763486193",
        "since=2026-11-31",
        "until=25:00",
    ] {
        let answer = client
            .get(&format!("repos/acme/public/commits?sha=dated&{query}"))
            .await;

        // Then GitHub answers 500 with an empty JSON body, as live cli/cli since=garbage did
        let shape = (answer.body.len(), answer.header("content-type"));
        assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR, "{query}");
        assert_eq!(shape, (0, "application/json; charset=utf-8"), "{query}");
    }
}

fn shas(operation_id: &str, a: &Answer) -> Vec<String> {
    valid(operation_id, a)
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["sha"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn refs_read_by_name_and_by_prefix_and_an_empty_match_is_an_empty_list() {
    // Given
    let s = server().await;
    let client = alice(&s);
    let main = head(&s, "refs/heads/main");
    // When
    let one = client.get("repos/acme/public/git/ref/heads/main").await;
    let tags = client
        .get("repos/acme/public/git/matching-refs/tags/v")
        .await;
    let none = client
        .get("repos/acme/public/git/matching-refs/tags/agent/")
        .await;
    let missing = client.get("repos/acme/public/git/ref/heads/nope").await;
    // Then
    assert_eq!(one.status, StatusCode::OK);
    let one = valid("git/get-ref", &one);
    assert_eq!(one["ref"], "refs/heads/main");
    assert_eq!(
        one["url"],
        format!(
            "{}/repos/acme/public/git/refs/heads/main",
            client.base().trim_end_matches('/')
        )
    );
    assert_eq!(one["object"]["type"], "commit");
    assert_eq!(one["object"]["sha"], main.to_string());
    let tags = valid("git/list-matching-refs", &tags);
    assert_eq!(tags.as_array().unwrap().len(), 1);
    assert_eq!(tags[0]["ref"], "refs/tags/v1.0.0");
    assert_eq!(tags[0]["object"]["type"], "tag");
    assert_eq!(none.status, StatusCode::OK);
    assert_eq!(none.json(), json!([]));
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_annotated_tag_reads_back_with_the_commit_it_tags() {
    // Given
    let s = server().await;
    let client = alice(&s);
    let tag = head(&s, "refs/tags/v1.0.0");
    let main = head(&s, "refs/heads/main");
    // When
    let answer = client
        .get(&format!("repos/acme/public/git/tags/{tag}"))
        .await;
    let not_a_tag = client
        .get(&format!("repos/acme/public/git/tags/{main}"))
        .await;
    // Then
    let body = valid("git/get-tag", &answer);
    assert_eq!(body["sha"], tag.to_string());
    assert_eq!(body["tag"], "v1.0.0");
    assert_eq!(body["object"]["type"], "commit");
    assert_eq!(body["object"]["sha"], main.to_string());
    assert_eq!(not_a_tag.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_hidden_repository_is_not_found_and_a_read_role_cannot_write() {
    // Given
    let s = server().await;
    let bob = GoGithub::new(&s).with_token(BOB_TOKEN);
    let carol = GoGithub::new(&s).with_token(CAROL_TOKEN);
    let new_blob = json!({"content": "x", "encoding": "utf-8"});
    let branch = json!({"ref": "refs/heads/b", "sha": head(&s, "refs/heads/main").to_string()});
    // When
    let hidden = bob.get("repos/acme/private/git/ref/heads/main").await;
    let hidden_contents = bob.get("repos/acme/private/contents/README.md").await;
    let hidden_commits = bob.get("repos/acme/private/commits").await;
    let read = carol.get("repos/acme/private/git/ref/heads/main").await;
    let write = carol.post("repos/acme/private/git/blobs", &new_blob).await;
    let public_write = bob.post("repos/acme/public/git/refs", &branch).await;
    // Then
    assert_eq!(hidden.status, StatusCode::NOT_FOUND);
    assert_eq!(hidden_contents.status, StatusCode::NOT_FOUND);
    assert_eq!(hidden_commits.status, StatusCode::NOT_FOUND);
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(write.status, StatusCode::FORBIDDEN);
    assert_eq!(public_write.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_blob_reads_back_as_json_and_as_raw_bytes() {
    // Given
    let s = server().await;
    let client = alice(&s);
    // When
    let made = client
        .post(
            "repos/acme/public/git/blobs",
            &json!({"content": "aGVsbG8K", "encoding": "base64"}),
        )
        .await;
    let bad = client
        .post(
            "repos/acme/public/git/blobs",
            &json!({"content": "x", "encoding": "rot13"}),
        )
        .await;
    let sha = made.json()["sha"].as_str().unwrap().to_owned();
    let path = format!("repos/acme/public/git/blobs/{sha}");
    let json_form = client.get(&path).await;
    let mut raw = Vec::new();
    for accept in ["application/vnd.github.raw", RAW_ACCEPT] {
        raw.push(get_with(&client, &path, &[("accept", accept)]).await);
    }
    let quoted = get_with(
        &client,
        &path,
        &[(
            "accept",
            "application/json;x=\"a, application/vnd.github.raw, b\"",
        )],
    )
    .await;
    let binary = client
        .post(
            "repos/acme/public/git/blobs",
            &json!({"content": "iVBORw0KGgoAAAANSUhEUg==", "encoding": "base64"}),
        )
        .await;
    let binary_path = format!(
        "repos/acme/public/git/blobs/{}",
        binary.json()["sha"].as_str().unwrap()
    );
    let binary_raw = get_with(
        &client,
        &binary_path,
        &[("accept", "application/vnd.github.raw")],
    )
    .await;
    // Then
    assert_eq!(made.status, StatusCode::CREATED);
    valid("git/create-blob", &made);
    assert_eq!(sha, "ce013625030ba8dba906f756967f9e9ca394464a");
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    let body = valid("git/get-blob", &json_form);
    assert_eq!(body["encoding"], "base64");
    assert_eq!(body["content"], "aGVsbG8K\n");
    assert_eq!(body["size"], 6);
    for raw in raw {
        assert_eq!(raw.status, StatusCode::OK);
        assert_eq!(raw.header("content-type"), "text/plain; charset=utf-8");
        assert_eq!(&raw.body[..], b"hello\n");
    }
    // And a raw type inside a quoted parameter is no range, as GitHub's Accept scan found no
    // range in a quoted comma on 2026-12-01, so the blob reads as JSON
    assert_eq!(valid("git/get-blob", &quoted)["content"], "aGVsbG8K\n");
    assert_eq!(binary_raw.status, StatusCode::OK);
    assert_eq!(
        binary_raw.header("content-type"),
        "application/octet-stream"
    );
    assert_eq!(&binary_raw.body[..4], b"\x89PNG");
}

#[tokio::test]
async fn a_tree_on_a_base_adds_nested_paths_and_deletes_null_shas() {
    // Given
    let s = server().await;
    let client = alice(&s);
    let base = at(&s, "feature:").id.to_string();
    let blob = client
        .post(
            "repos/acme/public/git/blobs",
            &json!({"content": "new\n", "encoding": "utf-8"}),
        )
        .await
        .json()["sha"]
        .clone();
    // When
    let made = client
        .post(
            "repos/acme/public/git/trees",
            &json!({"base_tree": base, "tree": [
                {"path": "docs/guide/a.md", "mode": "100644", "type": "blob", "sha": blob},
                {"path": "src/feature.txt", "mode": "100644", "type": "blob", "sha": null},
                {"path": "inline.txt", "mode": "100644", "type": "blob", "content": "inline\n"}
            ]}),
        )
        .await;
    let missing_blob = client
        .post(
            "repos/acme/public/git/trees",
            &json!({"tree": [{"path": "a", "mode": "100644", "type": "blob", "sha": ZERO_OID}]}),
        )
        .await;
    let delete_absent = client
        .post(
            "repos/acme/public/git/trees",
            &json!({"base_tree": base, "tree": [
                {"path": "src/absent.txt", "mode": "100644", "type": "blob", "sha": null}
            ]}),
        )
        .await;
    let tree = made.json()["sha"].as_str().unwrap().to_owned();
    let flat = client
        .get(&format!("repos/acme/public/git/trees/{tree}"))
        .await;
    let deep = client
        .get(&format!("repos/acme/public/git/trees/{tree}?recursive=1"))
        .await;
    let by_branch = client
        .get("repos/acme/public/git/trees/feature?recursive=1")
        .await;
    // Then
    assert_eq!(made.status, StatusCode::CREATED);
    valid("git/create-tree", &made);
    assert_eq!(missing_blob.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(delete_absent.status, StatusCode::UNPROCESSABLE_ENTITY);
    let paths = |a: &Answer| -> Vec<String> {
        valid("git/get-tree", a)["tree"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["path"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(paths(&flat), ["README.md", "docs", "inline.txt"]);
    assert_eq!(
        paths(&deep),
        [
            "README.md",
            "docs",
            "docs/guide",
            "docs/guide/a.md",
            "inline.txt"
        ]
    );
    assert!(paths(&by_branch).contains(&"src/feature.txt".to_owned()));
    let entries = deep.json()["tree"].clone();
    assert_eq!(entries[1]["type"], "tree");
    assert_eq!(entries[3]["type"], "blob");
    assert_eq!(entries[3]["size"], 4);
}

#[tokio::test]
async fn a_tree_ish_with_a_path_answers_the_subtree_at_that_path() {
    // Given
    let s = server().await;
    let client = alice(&s);
    let commit = head(&s, "refs/heads/feature");
    let root = at(&s, "feature:").id;
    let src = at(&s, "feature:src").id;
    let blob = at(&s, "feature:src/feature.txt").id;
    // When
    let from_commit = client
        .get(&format!("repos/acme/public/git/trees/{commit}:src"))
        .await;
    let from_tree = client
        .get(&format!("repos/acme/public/git/trees/{root}:src/"))
        .await;
    let to_blob = client
        .get("repos/acme/public/git/trees/feature:src/feature.txt")
        .await;
    let a_blob = client
        .get(&format!("repos/acme/public/git/trees/{blob}"))
        .await;
    let missing = client.get("repos/acme/public/git/trees/feature:nope").await;
    // Then
    for answer in [&from_commit, &from_tree] {
        assert_eq!(answer.status, StatusCode::OK);
        let body = valid("git/get-tree", answer);
        assert_eq!(body["sha"], src.to_string());
        assert_eq!(body["tree"][0]["path"], "feature.txt");
    }
    assert_eq!(to_blob.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a_blob.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_commit_and_a_ref_made_through_the_git_data_api_read_back() {
    // Given
    let s = server().await;
    let client = alice(&s);
    let main = head(&s, "refs/heads/main").to_string();
    let tree = at(&s, "main:").id.to_string();
    // When
    let made = client
        .post(
            "repos/acme/public/git/commits",
            &json!({"message": "m", "tree": tree, "parents": [main]}),
        )
        .await;
    let bad_tree = client
        .post(
            "repos/acme/public/git/commits",
            &json!({"message": "m", "tree": main}),
        )
        .await;
    let sha = made.json()["sha"].as_str().unwrap().to_owned();
    let work = json!({"ref": "refs/heads/work", "sha": sha});
    let created = client.post("repos/acme/public/git/refs", &work).await;
    let again = client.post("repos/acme/public/git/refs", &work).await;
    let bad_name = client
        .post(
            "repos/acme/public/git/refs",
            &json!({"ref": "work", "sha": sha}),
        )
        .await;
    let read = client.get("repos/acme/public/git/ref/heads/work").await;
    let fetched = client
        .get(&format!("repos/acme/public/git/commits/{sha}"))
        .await;
    let deleted = client
        .call(Method::DELETE, "repos/acme/public/git/refs/heads/work")
        .await;
    let gone = client.get("repos/acme/public/git/ref/heads/work").await;
    let deleted_again = client
        .call(Method::DELETE, "repos/acme/public/git/refs/heads/work")
        .await;
    // Then
    assert_eq!(made.status, StatusCode::CREATED);
    let body = valid("git/create-commit", &made);
    assert_eq!(body["tree"]["sha"], tree);
    assert_eq!(body["parents"][0]["sha"], main);
    assert_eq!(body["author"]["name"], "Alice");
    assert_eq!(body["author"]["email"], "alice@example.com");
    assert_eq!(body["verification"]["verified"], false);
    assert_eq!(body["verification"]["reason"], "unsigned");
    assert_eq!(bad_tree.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(created.status, StatusCode::CREATED);
    let url = format!(
        "{}/repos/acme/public/git/refs/heads/work",
        client.base().trim_end_matches('/')
    );
    assert_eq!(valid("git/create-ref", &created)["url"], url);
    assert_eq!(created.header("location"), url);
    assert_eq!(again.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(bad_name.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(read.json()["object"]["sha"], sha);
    assert_eq!(valid("git/get-commit", &fetched)["message"], "m");
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    assert_eq!(deleted_again.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_commit_the_app_makes_without_an_author_is_web_flow_signed() {
    // Given
    let s = server().await;
    s.server
        .services()
        .store
        .update(|tx| {
            let mut installation =
                (**tx.table::<Installations>().get(INSTALLATION_ID).unwrap()).clone();
            installation
                .permissions
                .insert("contents".to_owned(), Access::Write);
            tx.table_mut::<Installations>().replace(installation)?;
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: APP_TOKEN.into(),
                kind: TokenKind::Installation,
                app_id: Some(APP_ID),
                installation_id: Some(INSTALLATION_ID),
                user_id: None,
                repo_ids: None,
                permissions: BTreeMap::from([("contents".to_owned(), Access::Write)]),
                scopes: vec![],
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: s.clock.now(),
            })?;
            Ok(())
        })
        .unwrap();
    let app = GoGithub::new(&s).with_token(APP_TOKEN);
    let commit = json!({
        "message": "m",
        "tree": at(&s, "main:").id.to_string(),
        "parents": [head(&s, "refs/heads/main").to_string()],
    });
    let mut authored = commit.clone();
    authored["author"] = json!({"name": "A", "email": "a@example.com"});
    // When
    let by_app = app.post("repos/acme/public/git/commits", &commit).await;
    let by_app_as_author = app.post("repos/acme/public/git/commits", &authored).await;
    let by_user = alice(&s)
        .post("repos/acme/public/git/commits", &commit)
        .await;
    // Then
    let signed = valid("git/create-commit", &by_app);
    assert_eq!(signed["verification"]["verified"], true);
    assert_eq!(signed["verification"]["reason"], "valid");
    let fetched = app
        .get(&format!(
            "repos/acme/public/git/commits/{}",
            signed["sha"].as_str().unwrap()
        ))
        .await;
    assert_eq!(fetched.json()["verification"]["verified"], true);
    for unsigned in [&by_app_as_author, &by_user] {
        let body = valid("git/create-commit", unsigned);
        assert_eq!(body["verification"]["reason"], "unsigned");
    }
}

#[tokio::test]
async fn contents_answer_a_file_a_directory_the_root_and_raw_bytes_at_a_ref() {
    // Given
    let s = server().await;
    let client = alice(&s);
    let file_path = format!(
        "repos/acme/public/contents/{}?ref=feature",
        contents_path("src/feature.txt")
    );
    // When
    let file = client.get(&file_path).await;
    let dir = client
        .get("repos/acme/public/contents/src?ref=feature")
        .await;
    let root = client
        .get(&format!("repos/acme/public/contents/{}", contents_path("")))
        .await;
    let raw = get_with(
        &client,
        "repos/acme/public/contents/README.md",
        &[("accept", "application/vnd.github.raw")],
    )
    .await;
    let missing_on_main = client
        .get("repos/acme/public/contents/src/feature.txt")
        .await;
    let missing_ref = client
        .get("repos/acme/public/contents/README.md?ref=nope")
        .await;
    // Then
    let file = valid("repos/get-content", &file);
    assert_eq!(file["type"], "file");
    assert_eq!(file["path"], "src/feature.txt");
    assert_eq!(file["encoding"], "base64");
    assert_eq!(file["content"], "ZmVhdHVyZQo=\n");
    let dir = valid("repos/get-content", &dir);
    assert_eq!(dir[0]["name"], "feature.txt");
    assert_eq!(dir[0]["type"], "file");
    let root = valid("repos/get-content", &root);
    assert_eq!(root.as_array().unwrap().len(), 1);
    assert_eq!(root[0]["path"], "README.md");
    assert_eq!(raw.status, StatusCode::OK);
    assert_eq!(&raw.body[..], b"# public\n");
    assert_eq!(missing_on_main.status, StatusCode::NOT_FOUND);
    assert_eq!(missing_ref.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn contents_object_media_wraps_directory_entries() {
    let s = server().await;
    let client = alice(&s);
    for (path, reference, name, entry) in [
        ("", "main", "", "README.md"),
        ("src", "feature", "src", "feature.txt"),
    ] {
        let answer = get_with(
            &client,
            &format!("repos/acme/public/contents/{path}?ref={reference}"),
            &[("accept", "application/vnd.github.object+json")],
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(
            answer.header("content-type"),
            "application/json; charset=utf-8"
        );
        let directory = answer.json();
        assert_eq!(directory["type"], "dir");
        assert_eq!(directory["size"], 0);
        assert_eq!(directory["name"], name);
        assert_eq!(directory["path"], path);
        assert_eq!(directory["entries"][0]["name"], entry);
        assert_eq!(directory["download_url"], Value::Null);
    }
}

#[tokio::test]
async fn contents_raw_json_media_preserves_the_type_and_bytes() {
    let s = server().await;
    let client = alice(&s);
    for media in [
        "application/vnd.github.raw+json",
        "application/vnd.github.v3.raw+json",
        "application/vnd.github.v3.raw",
    ] {
        let answer = get_with(
            &client,
            "repos/acme/public/contents/README.md",
            &[("accept", media)],
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(
            answer.header("content-type"),
            format!("{media}; charset=utf-8")
        );
        assert_eq!(answer.body.as_ref(), b"# public\n");
    }
}

#[tokio::test]
async fn commits_list_by_branch_and_by_path_with_pages() {
    // Given
    let s = server().await;
    let client = alice(&s);
    let feature = head(&s, "refs/heads/feature").to_string();
    let main = head(&s, "refs/heads/main").to_string();
    // When
    let first = client
        .get("repos/acme/public/commits?per_page=1&sha=feature")
        .await;
    let second = client
        .get("repos/acme/public/commits?page=2&per_page=1&sha=feature")
        .await;
    let by_path = client
        .get("repos/acme/public/commits?path=src%2Ffeature.txt&per_page=1&sha=feature")
        .await;
    let readme = client
        .get("repos/acme/public/commits?path=README.md&sha=feature")
        .await;
    let missing = client.get("repos/acme/public/commits?sha=nope").await;
    // Then
    assert_eq!(shas("repos/list-commits", &first), [feature.as_str()]);
    assert!(first.header("link").contains("rel=\"next\""));
    assert_eq!(shas("repos/list-commits", &second), [main.as_str()]);
    assert_eq!(shas("repos/list-commits", &by_path), [feature.as_str()]);
    assert_eq!(shas("repos/list-commits", &readme), [main.as_str()]);
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

fn rels(answer: &Answer) -> Vec<(String, String)> {
    answer
        .header("link")
        .split(", ")
        .filter(|l| !l.is_empty())
        .map(|l| {
            let (url, rel) = l.split_once("; rel=").unwrap();
            let page = url.trim_end_matches('>').rsplit_once("page=").unwrap().1;
            (rel.trim_matches('"').to_owned(), page.to_owned())
        })
        .collect()
}

#[tokio::test]
async fn the_commit_list_and_compare_order_their_links_as_github_does() {
    // Given feature two commits deep and a branch two commits ahead of main
    let s = server().await;
    let client = alice(&s);
    commit_on(&s, PUBLIC_REPO_ID, ALICE_ID, "two", "one.txt");
    commit_on(&s, PUBLIC_REPO_ID, ALICE_ID, "two", "two.txt");
    let list = "repos/acme/public/commits?sha=feature&per_page=1";
    let compare = "repos/acme/public/compare/main...two?per_page=1";
    let r = |rel: &str, page: &str| (rel.to_owned(), page.to_owned());

    // When the first, the last and a later page of each are read
    for (path, expected) in [
        (list.to_owned(), vec![r("next", "2"), r("last", "2")]),
        (
            format!("{list}&page=2"),
            vec![
                r("next", "3"),
                r("last", "2"),
                r("first", "1"),
                r("prev", "1"),
            ],
        ),
        (
            format!("{list}&page=3"),
            vec![r("first", "1"), r("prev", "2")],
        ),
        (
            "repos/acme/public/commits?sha=feature&per_page=2".to_owned(),
            vec![r("next", "2"), r("last", "1")],
        ),
        (
            "repos/acme/public/commits?sha=feature&per_page=3".to_owned(),
            vec![],
        ),
        (
            format!("{list}&page=5"),
            vec![r("first", "1"), r("prev", "4")],
        ),
        (
            compare.to_owned(),
            vec![r("last", "2"), r("next", "2"), r("first", "1")],
        ),
        (
            format!("{compare}&page=2"),
            vec![r("last", "2"), r("first", "1"), r("prev", "1")],
        ),
        (
            format!("{compare}&page=9"),
            vec![r("last", "2"), r("first", "1"), r("prev", "8")],
        ),
    ] {
        let answer = client.get(&path).await;

        // Then the links come in live cli/cli's order for commits and compare/v2.0.0...v2.1.0, and a
        // full page of commits links the next page, as octocat/Hello-World's three commits do at
        // page=3&per_page=1 (gh api, 2026-11-24)
        assert_eq!(answer.status, StatusCode::OK, "{path}");
        assert_eq!(rels(&answer), expected, "{path}");
    }
}

#[tokio::test]
async fn a_byte_outside_ascii_in_accept_keeps_the_other_ranges() {
    // Given an Accept header whose first range holds a byte that is not UTF-8, which Rack hands
    // to Sinatra's scan as an ordinary character
    let s = server().await;
    let client = alice(&s);
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::ACCEPT,
        http::HeaderValue::from_bytes(b"text/html; x=\xe9, application/vnd.github.raw").unwrap(),
    );

    // When the client reads a file with it
    let answer = client
        .call_headers(Method::GET, "repos/acme/public/contents/README.md", headers)
        .await;

    // Then the raw range still chooses the raw answer, typed by both ranges
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.header("content-type"),
        "text/html,application/vnd.github.raw; charset=utf-8"
    );
    assert!(answer.body.starts_with(b"# public"));
}

#[tokio::test]
async fn a_form_range_with_a_json_format_or_before_a_lower_wildcard_answers_that_form() {
    // Given a commit, and Accept headers whose answers GitHub gave for octocat/Hello-World on
    // 2026-12-01: a diff or sha range with a `+json` format, and a diff range before a `*/*`
    // of lower quality
    let s = server().await;
    let client = alice(&s);
    let feature = head(&s, "refs/heads/feature").to_string();
    let commit = "repos/acme/public/commits/feature";
    for (accept, types, start) in [
        (
            "application/vnd.github.diff+json",
            "application/vnd.github.diff+json",
            "diff --git",
        ),
        (
            "application/vnd.github.sha+json",
            "application/vnd.github.sha+json",
            feature.as_str(),
        ),
        (
            "application/vnd.github.diff, */*;q=0.1",
            "application/vnd.github.diff,*/*",
            "diff --git",
        ),
    ] {
        // When
        let answer = get_with(&client, commit, &[("accept", accept)]).await;
        // Then
        assert_eq!(answer.status, StatusCode::OK, "{accept}");
        assert_eq!(
            answer.header("content-type"),
            format!("{types}; charset=utf-8"),
            "{accept}"
        );
        assert!(answer.body.starts_with(start.as_bytes()), "{accept}");
    }
}

#[tokio::test]
async fn a_raw_diff_sha_or_object_answer_follows_the_ranked_github_ranges() {
    // Given a file, a directory, a blob and a commit, and Accept headers whose answers GitHub
    // gave for octocat/Hello-World and octocat/Spoon-Knife on 2026-12-01: the form that a
    // GitHub range names unless a first ranked `*/*` asks for JSON, a diff over a patch over a
    // sha in any order, and the media types of every range in ranked order as the type of a
    // raw, diff, patch or sha answer. A GitHub range may have any type, a quoted comma stays
    // inside its range, and only a content read takes `vnd.` in upper case
    let s = server().await;
    let client = alice(&s);
    let blob = client
        .post(
            "repos/acme/public/git/blobs",
            &json!({"content": "aGVsbG8K", "encoding": "base64"}),
        )
        .await;
    let blob = format!(
        "repos/acme/public/git/blobs/{}",
        blob.json()["sha"].as_str().unwrap()
    );
    let feature = head(&s, "refs/heads/feature").to_string();
    let (file, dir, commit, compare) = (
        "repos/acme/public/contents/README.md",
        "repos/acme/public/contents/src?ref=feature",
        "repos/acme/public/commits/feature",
        "repos/acme/public/compare/main...feature",
    );
    let json = "application/json; charset=utf-8";
    let cases = [
        (
            file,
            "Application/vnd.github.raw",
            "Application/vnd.github.raw",
            "# public",
        ),
        (file, "*/*, application/vnd.github.raw;q=0.4", json, "{"),
        (
            file,
            "application/json, application/vnd.github.raw",
            "application/json,application/vnd.github.raw",
            "# public",
        ),
        (
            file,
            "text/html, application/vnd.github.raw",
            "text/html,application/vnd.github.raw",
            "# public",
        ),
        (
            file,
            "application/vnd.github.raw;x=1, */*",
            "application/vnd.github.raw,*/*",
            "# public",
        ),
        (
            dir,
            "application/vnd.github.object;q=0.5, application/json",
            json,
            "{",
        ),
        (
            file,
            r#"application/vnd.github.raw;x="a,b", application/json"#,
            "application/vnd.github.raw,application/json",
            "# public",
        ),
        (
            file,
            "application/json, application/vnd.github.raw+json",
            "application/json,application/vnd.github.raw+json",
            "# public",
        ),
        (
            file,
            "application/VND.GitHub.v3.raw",
            "application/VND.GitHub.v3.raw",
            "# public",
        ),
        (
            file,
            "audio/vnd.github.raw",
            "audio/vnd.github.raw",
            "# public",
        ),
        (file, "application/VND.github+json", json, "{"),
        (dir, "application/VND.github.object", json, "{"),
        (&blob, "Application/vnd.github.raw", "text/plain", "hello"),
        (&blob, "audio/vnd.github.raw", "text/plain", "hello"),
        (&blob, "*/*, application/vnd.github.raw;q=0.4", json, "{"),
        (
            commit,
            "audio/vnd.github.diff",
            "audio/vnd.github.diff",
            "diff --git",
        ),
        (
            commit,
            "audio/vnd.github.sha",
            "audio/vnd.github.sha",
            &feature,
        ),
        (
            compare,
            "audio/vnd.github.diff",
            "audio/vnd.github.diff",
            "diff --git",
        ),
        (
            commit,
            "application/vnd.github.patch, application/vnd.github.diff;q=0.5",
            "application/vnd.github.patch,application/vnd.github.diff",
            "diff --git",
        ),
        (
            commit,
            "application/vnd.github.patch;q=0.5, application/vnd.github.diff",
            "application/vnd.github.diff,application/vnd.github.patch",
            "diff --git",
        ),
        (
            commit,
            "application/vnd.github.sha, application/vnd.github.diff",
            "application/vnd.github.sha,application/vnd.github.diff",
            "diff --git",
        ),
        (
            commit,
            "application/vnd.github.sha;q=0.5, application/vnd.github.patch",
            "application/vnd.github.patch,application/vnd.github.sha",
            "From ",
        ),
        (
            commit,
            "application/json, application/vnd.github.sha",
            "application/json,application/vnd.github.sha",
            &feature,
        ),
        (
            file,
            "*/*, application/vnd.github.raw",
            "application/vnd.github.raw,*/*",
            "# public",
        ),
        (
            file,
            "application/*, application/vnd.github.raw;q=0.5",
            "application/*,application/vnd.github.raw",
            "# public",
        ),
    ];
    for (path, accept, types, start) in cases {
        // When
        let answer = get_with(&client, path, &[("accept", accept)]).await;
        // Then
        assert_eq!(answer.status, StatusCode::OK, "{accept}");
        let content_type = if types == json {
            json.to_owned()
        } else {
            format!("{types}; charset=utf-8")
        };
        assert_eq!(answer.header("content-type"), content_type, "{accept}");
        assert!(answer.body.starts_with(start.as_bytes()), "{accept}");
    }
    for (path, accept) in [
        (blob.as_str(), "application/VND.github.raw"),
        (commit, "application/VND.github.diff"),
        (compare, "application/VND.github.diff"),
    ] {
        // When a read other than the content read gets vnd. in upper case
        let answer = get_with(&client, path, &[("accept", accept)]).await;
        // Then GitHub refuses the header
        assert_eq!(answer.status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{path}");
    }
}

#[tokio::test]
async fn a_commit_reads_with_its_files_and_as_a_sha_with_a_conditional_answer() {
    // Given
    let s = server().await;
    let client = alice(&s);
    let feature = head(&s, "refs/heads/feature").to_string();
    let main = head(&s, "refs/heads/main");
    let etag = format!("\"{feature}\"");
    // When
    let full = client.get("repos/acme/public/commits/feature").await;
    let root = client
        .get(&format!("repos/acme/public/commits/{main}"))
        .await;
    let paged = client
        .get("repos/acme/public/commits/feature?per_page=1")
        .await;
    let sha = get_with(
        &client,
        "repos/acme/public/commits/feature",
        &[("accept", SHA_ACCEPT)],
    )
    .await;
    let unchanged = get_with(
        &client,
        "repos/acme/public/commits/feature",
        &[("accept", SHA_ACCEPT), ("if-none-match", &etag)],
    )
    .await;
    let missing = client.get("repos/acme/public/commits/nope").await;
    // Then
    let body = valid("repos/get-commit", &full);
    assert_eq!(body["sha"], feature);
    assert_eq!(body["parents"][0]["sha"], main.to_string());
    assert_eq!(body["files"][0]["filename"], "src/feature.txt");
    assert_eq!(body["files"][0]["status"], "added");
    assert_eq!(body["files"][0]["additions"], 1);
    assert_eq!(body["stats"]["total"], 1);
    let root = valid("repos/get-commit", &root);
    assert_eq!(root["files"][0]["filename"], "README.md");
    assert_eq!(root["files"][0]["patch"], "@@ -0,0 +1 @@\n+# public");
    let paged = valid("repos/get-commit", &paged);
    assert_eq!(paged["files"].as_array().unwrap().len(), 1);
    assert_eq!(sha.status, StatusCode::OK);
    assert_eq!(
        sha.header("content-type"),
        "application/vnd.github.v3.sha; charset=utf-8"
    );
    assert_eq!(std::str::from_utf8(&sha.body).unwrap(), feature);
    assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);
    assert_eq!(missing.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn compare_counts_commits_both_ways_and_pages_its_commits() {
    // Given
    let s = server().await;
    let client = alice(&s);
    let feature = head(&s, "refs/heads/feature").to_string();
    let main = head(&s, "refs/heads/main").to_string();
    let develop = commit_on(&s, PUBLIC_REPO_ID, ALICE_ID, "develop", "dev.txt");
    commit_on(&s, PUBLIC_REPO_ID, ALICE_ID, "feature", "more.txt");
    // When
    let page_one = client
        .get("repos/acme/public/compare/develop...feature?per_page=1")
        .await;
    let page_two = client
        .get("repos/acme/public/compare/develop...feature?page=2&per_page=1")
        .await;
    let by_sha = client
        .get(&format!("repos/acme/public/compare/{develop}...{feature}"))
        .await;
    let two_dots = client
        .get("repos/acme/public/compare/develop..feature")
        .await;
    let same = client.get("repos/acme/public/compare/main...main").await;
    let behind = client.get("repos/acme/public/compare/develop...main").await;
    let missing = client.get("repos/acme/public/compare/main...nope").await;
    // Then
    let one = valid("repos/compare-commits", &page_one);
    assert_eq!(one["status"], "diverged");
    assert_eq!(one["ahead_by"], 2);
    assert_eq!(one["behind_by"], 1);
    assert_eq!(one["total_commits"], 2);
    assert_eq!(one["merge_base_commit"]["sha"], main);
    assert_eq!(one["commits"].as_array().unwrap().len(), 1);
    assert_eq!(one["commits"][0]["sha"], feature);
    let files: Vec<&str> = one["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["filename"].as_str().unwrap())
        .collect();
    assert_eq!(files, ["more.txt", "src/feature.txt"]);
    assert!(page_one.header("link").contains("rel=\"next\""));
    let two = valid("repos/compare-commits", &page_two);
    assert_eq!(two["commits"].as_array().unwrap().len(), 1);
    assert_ne!(two["commits"][0]["sha"], feature);
    assert!(two.get("files").is_none());
    assert_eq!(valid("repos/compare-commits", &by_sha)["behind_by"], 1);
    assert_eq!(two_dots.status, StatusCode::NOT_FOUND);
    assert_eq!(valid("repos/compare-commits", &same)["status"], "identical");
    assert_eq!(valid("repos/compare-commits", &behind)["status"], "behind");
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unpaged_compare_keeps_the_tail_in_chronological_order() {
    let commits: Vec<_> = (1..=251)
        .map(|n| json!({"branch":"feature", "message": n.to_string(), "files":{"file": n.to_string()}}))
        .collect();
    let s = TestServer::builder()
        .fixture()
        .register(hubdouble_api_gitdata::register)
        .entry(json!({
            "kind":"repository", "owner":"acme", "name":"long-history",
            "files":{"file":"base"}, "commits":commits,
        }))
        .start()
        .await;
    let client = alice(&s);
    let path = "repos/acme/long-history/compare/main...feature";
    let answer = client.get(path).await;
    assert_eq!(answer.status, StatusCode::OK);
    let body = valid("repos/compare-commits", &answer);
    assert_eq!(body["total_commits"], 251);
    let shown = body["commits"].as_array().unwrap();
    assert_eq!(shown.len(), 250);
    for (commit, n) in shown.iter().zip(2..=251) {
        assert_eq!(commit["commit"]["message"], n.to_string());
    }
    let head = client.get("repos/acme/long-history/commits/feature").await;
    assert_eq!(shown[249]["sha"], head.json()["sha"]);
    let first = client.get(&format!("{path}?per_page=1")).await.json();
    assert_eq!(first["commits"][0]["commit"]["message"], "1");
}

#[tokio::test]
async fn a_head_pushed_only_to_a_fork_compares_through_the_parent() {
    // Given
    let s = TestServer::builder()
        .fixture()
        .entry(json!({"kind": "repository", "owner": BOB, "name": "public",
                      "fork_of": "acme/public"}))
        .register(hubdouble_api_gitdata::register)
        .start()
        .await;
    let fork = s
        .server
        .services()
        .store
        .view(|tx| {
            Ok(tx
                .table::<Repos>()
                .iter()
                .find(|r| r.fork_of == Some(PUBLIC_REPO_ID))
                .map(|r| r.id))
        })
        .unwrap()
        .unwrap();
    let pushed = commit_on(&s, fork, BOB_ID, "fix", "fix.txt");
    let client = alice(&s);
    // When
    let by_ref = client
        .get(&format!("repos/acme/public/compare/main...{BOB}:fix"))
        .await;
    let by_repo = client
        .get(&format!(
            "repos/acme/public/compare/main...{BOB}:public:fix"
        ))
        .await;
    let by_sha = client
        .get(&format!("repos/acme/public/compare/main...{pushed}"))
        .await;
    // Then
    for answer in [&by_ref, &by_repo, &by_sha] {
        let body = valid("repos/compare-commits", answer);
        assert_eq!(body["ahead_by"], 1);
        assert_eq!(body["commits"][0]["sha"], pushed.to_string());
        assert_eq!(body["files"][0]["filename"], "fix.txt");
    }
}

#[tokio::test]
async fn merges_answer_created_nothing_to_merge_and_conflict() {
    // Given
    let s = server().await;
    let client = alice(&s);
    let develop = head(&s, "refs/heads/develop").to_string();
    let feature = head(&s, "refs/heads/feature").to_string();
    commit_on(&s, PUBLIC_REPO_ID, ALICE_ID, "left", "same.txt");
    commit_on(&s, PUBLIC_REPO_ID, ALICE_ID, "right", "same.txt");
    let merge =
        |base: &str, head: &str| json!({"base": base, "head": head, "commit_message": "merge it"});
    // When
    let made = client
        .post("repos/acme/public/merges", &merge("develop", "feature"))
        .await;
    let again = client
        .post("repos/acme/public/merges", &merge("develop", "feature"))
        .await;
    let first = client
        .post("repos/acme/public/merges", &merge("main", "left"))
        .await;
    let conflict = client
        .post("repos/acme/public/merges", &merge("main", "right"))
        .await;
    let no_base = client
        .post("repos/acme/public/merges", &merge("nope", "feature"))
        .await;
    let no_head = client
        .post("repos/acme/public/merges", &merge("develop", "nope"))
        .await;
    let denied = GoGithub::new(&s)
        .with_token(BOB_TOKEN)
        .post("repos/acme/public/merges", &merge("main", "feature"))
        .await;
    // Then
    assert_eq!(made.status, StatusCode::CREATED);
    let body = valid("repos/merge", &made);
    assert_eq!(body["parents"][0]["sha"], develop);
    assert_eq!(body["parents"][1]["sha"], feature);
    assert_eq!(body["commit"]["message"], "merge it");
    assert_eq!(head(&s, "refs/heads/develop").to_string(), body["sha"]);
    assert_eq!(again.status, StatusCode::NO_CONTENT);
    assert_eq!(first.status, StatusCode::CREATED);
    assert_eq!(conflict.status, StatusCode::CONFLICT);
    assert_eq!(no_base.status, StatusCode::NOT_FOUND);
    assert_eq!(no_head.status, StatusCode::NOT_FOUND);
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_merge_into_a_branch_named_like_a_full_ref_moves_only_that_branch() {
    // Given branches release and refs/heads/release at different tips
    let s = server().await;
    let release = commit_on(&s, PUBLIC_REPO_ID, ALICE_ID, "release", "release.txt");
    commit_on(&s, PUBLIC_REPO_ID, ALICE_ID, "topic", "topic.txt");
    let main = head(&s, "refs/heads/main");
    let services = s.server.services();
    services
        .store
        .update(|tx| {
            let full = "refs/heads/refs/heads/release";
            Ok(services.git.update_ref(
                tx,
                PUBLIC_REPO_ID,
                ALICE_ID,
                full,
                None,
                Some(main),
                false,
            )?)
        })
        .unwrap();
    // When
    let made = alice(&s)
        .post(
            "repos/acme/public/merges",
            &json!({"base": "refs/heads/release", "head": "topic"}),
        )
        .await;
    // Then
    assert_eq!(made.status, StatusCode::CREATED);
    let body = valid("repos/merge", &made);
    assert_eq!(body["parents"][0]["sha"], main.to_string());
    assert_eq!(
        head(&s, "refs/heads/refs/heads/release").to_string(),
        body["sha"]
    );
    assert_eq!(head(&s, "refs/heads/release"), release);
}

async fn submodule_commit(client: &GoGithub, parent: &str, at: &str) -> String {
    let base = client
        .get(&format!("repos/acme/public/git/commits/{parent}"))
        .await
        .json();
    let tree = client
        .post(
            "repos/acme/public/git/trees",
            &json!({"base_tree": base["tree"]["sha"],
                    "tree": [{"path": "vendor/lib", "mode": "160000", "type": "commit",
                              "sha": at}]}),
        )
        .await
        .json();
    let commit = client
        .post(
            "repos/acme/public/git/commits",
            &json!({"message": "move the submodule", "tree": tree["sha"], "parents": [parent]}),
        )
        .await;
    assert_eq!(commit.status, StatusCode::CREATED, "{}", commit.json());
    commit.json()["sha"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_commit_lists_a_submodule_change_with_its_subproject_commit_lines() {
    // Given a commit that adds a submodule and one that moves it to another commit
    let s = server().await;
    let client = alice(&s);
    let main = head(&s, "refs/heads/main").to_string();
    let (old, new) = (
        "ce2ed84d6f16fc1919fd6bc32be4fd65b25ae6eb",
        "b56c4c54483e64aea6146c0bdda085bae6545a1e",
    );
    let added = submodule_commit(&client, &main, old).await;
    let modified = submodule_commit(&client, &added, new).await;
    // When each commit is read
    let added = valid(
        "repos/get-commit",
        &client
            .get(&format!("repos/acme/public/commits/{added}"))
            .await,
    );
    let modified = valid(
        "repos/get-commit",
        &client
            .get(&format!("repos/acme/public/commits/{modified}"))
            .await,
    );
    // Then each file entry counts and shows the subproject commit lines, as GitHub does
    let file = &added["files"][0];
    assert_eq!(file["filename"], "vendor/lib");
    assert_eq!(file["status"], "added");
    assert_eq!(
        [&file["additions"], &file["deletions"], &file["changes"]],
        [&json!(1), &json!(0), &json!(1)]
    );
    assert_eq!(
        file["patch"],
        format!("@@ -0,0 +1 @@\n+Subproject commit {old}")
    );
    let file = &modified["files"][0];
    assert_eq!(file["status"], "modified");
    assert_eq!(
        [&file["additions"], &file["deletions"], &file["changes"]],
        [&json!(1), &json!(1), &json!(2)]
    );
    assert_eq!(
        file["patch"],
        format!("@@ -1 +1 @@\n-Subproject commit {old}\n+Subproject commit {new}")
    );
    // And, as live hillerlab/TOGA2 commit 52590902 gives a submodule entry, it has no blob
    // or raw link and keeps its contents link
    for commit in [&added, &modified] {
        let file = &commit["files"][0];
        assert_eq!([&file["blob_url"], &file["raw_url"]], [&Value::Null; 2]);
        let contents = file["contents_url"].as_str().unwrap();
        let expected = format!(
            "/contents/vendor%2Flib?ref={}",
            commit["sha"].as_str().unwrap()
        );
        assert!(contents.ends_with(&expected), "{contents}");
    }
}

async fn tree_commit(client: &GoGithub, parent: &str, entries: &Value) -> String {
    let base = client
        .get(&format!("repos/acme/public/git/commits/{parent}"))
        .await
        .json();
    let tree = client
        .post(
            "repos/acme/public/git/trees",
            &json!({"base_tree": base["tree"]["sha"], "tree": entries}),
        )
        .await
        .json();
    let commit = client
        .post(
            "repos/acme/public/git/commits",
            &json!({"message": "change", "tree": tree["sha"], "parents": [parent]}),
        )
        .await;
    assert_eq!(commit.status, StatusCode::CREATED, "{}", commit.json());
    commit.json()["sha"].as_str().unwrap().to_owned()
}

const TYPE_CHANGE_DIFF: &str = "diff --git a/link b/link
deleted file mode 100644
index ce01362..0000000
--- a/link
+++ /dev/null
@@ -1 +0,0 @@
-hello
diff --git a/link b/link
new file mode 120000
index 0000000..1de5659
--- /dev/null
+++ b/link
@@ -0,0 +1 @@
+target
\\ No newline at end of file
diff --git a/vendor/lib b/vendor/lib
deleted file mode 160000
index ce2ed84..0000000
--- a/vendor/lib
+++ /dev/null
@@ -1 +0,0 @@
-Subproject commit ce2ed84d6f16fc1919fd6bc32be4fd65b25ae6eb
diff --git a/vendor/lib b/vendor/lib
new file mode 100644
index 0000000..a65b417
--- /dev/null
+++ b/vendor/lib
@@ -0,0 +1 @@
+lib
";

const TYPE_CHANGE_STAT: &str = " link       | 2 +-
 vendor/lib | 2 +-
 2 files changed, 2 insertions(+), 2 deletions(-)
 mode change 100644 => 120000 link
 mode change 160000 => 100644 vendor/lib
";

#[tokio::test]
async fn a_change_of_entry_type_is_a_removal_and_an_addition_of_the_path() {
    // Given a file link and a submodule vendor/lib, and a commit that makes link a symlink
    // and vendor/lib a file
    let s = server().await;
    let client = alice(&s);
    let main = head(&s, "refs/heads/main").to_string();
    let module = "ce2ed84d6f16fc1919fd6bc32be4fd65b25ae6eb";
    let before = tree_commit(
        &client,
        &main,
        &json!([{"path": "link", "mode": "100644", "type": "blob", "content": "hello\n"},
                {"path": "vendor/lib", "mode": "160000", "type": "commit", "sha": module}]),
    )
    .await;
    let changed = tree_commit(
        &client,
        &before,
        &json!([{"path": "link", "mode": "120000", "type": "blob", "content": "target"},
                {"path": "vendor/lib", "mode": "100644", "type": "blob", "content": "lib\n"}]),
    )
    .await;
    // When the commit is read as JSON, as a diff and as a patch
    let commit = format!("repos/acme/public/commits/{changed}");
    let read = valid("repos/get-commit", &client.get(&commit).await);
    let diff = get_with(
        &client,
        &commit,
        &[("accept", "application/vnd.github.diff")],
    )
    .await;
    let patch = get_with(
        &client,
        &commit,
        &[("accept", "application/vnd.github.patch")],
    )
    .await;
    // Then each path is removed and then added, as GitHub's JSON and git's patch output give
    // a change of entry type, and the diffstat keeps one line per path, as git's does
    let entries: Vec<Value> = read["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            json!([
                f["filename"],
                f["status"],
                f["additions"],
                f["deletions"],
                f["patch"]
            ])
        })
        .collect();
    assert_eq!(
        entries,
        [
            json!(["link", "removed", 0, 1, "@@ -1 +0,0 @@\n-hello"]),
            json!([
                "link",
                "added",
                1,
                0,
                "@@ -0,0 +1 @@\n+target\n\\ No newline at end of file"
            ]),
            json!([
                "vendor/lib",
                "removed",
                0,
                1,
                format!("@@ -1 +0,0 @@\n-Subproject commit {module}")
            ]),
            json!(["vendor/lib", "added", 1, 0, "@@ -0,0 +1 @@\n+lib"]),
        ]
    );
    assert_eq!(
        read["stats"],
        json!({"additions": 2, "deletions": 2, "total": 4})
    );
    assert_eq!(std::str::from_utf8(&diff.body).unwrap(), TYPE_CHANGE_DIFF);
    let patch = std::str::from_utf8(&patch.body).unwrap();
    assert!(
        patch.contains(&format!("---\n{TYPE_CHANGE_STAT}\n{TYPE_CHANGE_DIFF}")),
        "{patch}"
    );
}

const KIND_RENAME_DIFF: &str = "diff --git a/a.txt b/a.txt
deleted file mode 100644
index 1de5659..0000000
--- a/a.txt
+++ /dev/null
@@ -1 +0,0 @@
-target
\\ No newline at end of file
diff --git a/link b/link
new file mode 120000
index 0000000..1de5659
--- /dev/null
+++ b/link
@@ -0,0 +1 @@
+target
\\ No newline at end of file
diff --git a/run.txt b/run.sh
old mode 100644
new mode 100755
similarity index 100%
rename from run.txt
rename to run.sh
";

#[tokio::test]
async fn a_removed_file_and_an_added_symlink_with_one_blob_are_not_a_rename() {
    // Given files a.txt and run.txt, and a commit that removes both and adds a symlink link
    // with the blob of a.txt and an executable run.sh with the blob of run.txt
    let s = server().await;
    let client = alice(&s);
    let main = head(&s, "refs/heads/main").to_string();
    let before = tree_commit(
        &client,
        &main,
        &json!([{"path": "a.txt", "mode": "100644", "type": "blob", "content": "target"},
                {"path": "run.txt", "mode": "100644", "type": "blob", "content": "run\n"}]),
    )
    .await;
    let changed = tree_commit(
        &client,
        &before,
        &json!([{"path": "a.txt", "mode": "100644", "type": "blob", "sha": null},
                {"path": "run.txt", "mode": "100644", "type": "blob", "sha": null},
                {"path": "link", "mode": "120000", "type": "blob", "content": "target"},
                {"path": "run.sh", "mode": "100755", "type": "blob", "content": "run\n"}]),
    )
    .await;
    // When the commit is read as JSON and as a diff
    let commit = format!("repos/acme/public/commits/{changed}");
    let read = valid("repos/get-commit", &client.get(&commit).await);
    let diff = get_with(
        &client,
        &commit,
        &[("accept", "application/vnd.github.diff")],
    )
    .await;
    // Then the symlink is an addition beside the removal, as git diff -M gives a change of
    // entry kind, and the executable is a rename, as a mode change keeps the kind
    let entries: Vec<Value> = read["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| json!([f["filename"], f["status"], f["previous_filename"]]))
        .collect();
    assert_eq!(
        entries,
        [
            json!(["a.txt", "removed", null]),
            json!(["link", "added", null]),
            json!(["run.sh", "renamed", "run.txt"]),
        ]
    );
    assert_eq!(std::str::from_utf8(&diff.body).unwrap(), KIND_RENAME_DIFF);
}

const BASENAME_RENAME_DIFF: &str = "diff --git a/a/notes.txt b/a/notes.txt
deleted file mode 100644
index 01e6138..0000000
--- a/a/notes.txt
+++ /dev/null
@@ -1 +0,0 @@
-same content
diff --git a/b/x.txt b/c/x.txt
similarity index 100%
rename from b/x.txt
rename to c/x.txt
";

#[tokio::test]
async fn an_exact_rename_takes_the_removed_file_of_the_same_basename() {
    // Given files a/notes.txt and b/x.txt of one content, and a commit that removes both and
    // adds c/x.txt with that content
    let s = server().await;
    let client = alice(&s);
    let main = head(&s, "refs/heads/main").to_string();
    let before = tree_commit(
        &client,
        &main,
        &json!([{"path": "a/notes.txt", "mode": "100644", "type": "blob", "content": "same content\n"},
                {"path": "b/x.txt", "mode": "100644", "type": "blob", "content": "same content\n"}]),
    )
    .await;
    let changed = tree_commit(
        &client,
        &before,
        &json!([{"path": "a/notes.txt", "mode": "100644", "type": "blob", "sha": null},
                {"path": "b/x.txt", "mode": "100644", "type": "blob", "sha": null},
                {"path": "c/x.txt", "mode": "100644", "type": "blob", "content": "same content\n"}]),
    )
    .await;
    // When the commit is read as JSON and as a diff
    let commit = format!("repos/acme/public/commits/{changed}");
    let read = valid("repos/get-commit", &client.get(&commit).await);
    let diff = get_with(
        &client,
        &commit,
        &[("accept", "application/vnd.github.diff")],
    )
    .await;
    // Then c/x.txt is renamed from b/x.txt and a/notes.txt is removed, as git diff -M prefers
    // a source of the same basename among identical candidates
    let entries: Vec<Value> = read["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| json!([f["filename"], f["status"], f["previous_filename"]]))
        .collect();
    assert_eq!(
        entries,
        [
            json!(["a/notes.txt", "removed", null]),
            json!(["c/x.txt", "renamed", "b/x.txt"]),
        ]
    );
    assert_eq!(
        std::str::from_utf8(&diff.body).unwrap(),
        BASENAME_RENAME_DIFF
    );
}

fn entry_links(entry: &Value) -> [String; 3] {
    ["blob_url", "raw_url", "contents_url"].map(|k| entry[k].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn a_removed_entry_links_to_the_old_side_of_a_commit_and_a_compare() {
    // Given a commit that adds gone.txt, a commit on it that removes gone.txt, and another
    // commit on the first that adds other.txt
    let s = server().await;
    let client = alice(&s);
    let main = head(&s, "refs/heads/main").to_string();
    let before = tree_commit(
        &client,
        &main,
        &json!([{"path": "gone.txt", "mode": "100644", "type": "blob", "content": "gone\n"}]),
    )
    .await;
    let removed = tree_commit(
        &client,
        &before,
        &json!([{"path": "gone.txt", "mode": "100644", "type": "blob", "sha": null}]),
    )
    .await;
    let other = tree_commit(
        &client,
        &before,
        &json!([{"path": "other.txt", "mode": "100644", "type": "blob", "content": "o\n"}]),
    )
    .await;
    // When the removing commit is read and compared against the other commit
    let commit = valid(
        "repos/get-commit",
        &client
            .get(&format!("repos/acme/public/commits/{removed}"))
            .await,
    );
    let compare = valid(
        "repos/compare-commits-with-basehead",
        &client
            .get(&format!("repos/acme/public/compare/{other}...{removed}"))
            .await,
    );
    // Then the removed entry links to the first parent of the commit and to the merge base
    // of the compare, as GitHub's removed entries do
    let expected = [
        format!("/acme/public/blob/{before}/gone.txt"),
        format!("/acme/public/raw/{before}/gone.txt"),
        format!("/repos/acme/public/contents/gone.txt?ref={before}"),
    ];
    for entry in [&commit["files"][0], &compare["files"][0]] {
        assert_eq!(entry["status"], "removed");
        let links = entry_links(entry);
        for (link, tail) in links.iter().zip(&expected) {
            assert!(link.ends_with(tail.as_str()), "{link} {tail}");
        }
    }
}

#[tokio::test]
async fn a_nested_path_is_one_escaped_segment_in_the_links_of_a_commit_file() {
    // Given a commit that adds docs/guide.md
    let s = server().await;
    let client = alice(&s);
    let main = head(&s, "refs/heads/main").to_string();
    let added = tree_commit(
        &client,
        &main,
        &json!([{"path": "docs/guide.md", "mode": "100644", "type": "blob", "content": "g\n"}]),
    )
    .await;
    // When the commit is read
    let commit = valid(
        "repos/get-commit",
        &client
            .get(&format!("repos/acme/public/commits/{added}"))
            .await,
    );
    // Then each link writes the path with %2F for its slash, as live hillerlab/TOGA2 commit
    // 52590902 does
    let expected = [
        format!("/acme/public/blob/{added}/docs%2Fguide.md"),
        format!("/acme/public/raw/{added}/docs%2Fguide.md"),
        format!("/repos/acme/public/contents/docs%2Fguide.md?ref={added}"),
    ];
    let entry = &commit["files"][0];
    assert_eq!(entry["filename"], "docs/guide.md");
    for (link, tail) in entry_links(entry).iter().zip(&expected) {
        assert!(link.ends_with(tail.as_str()), "{link} {tail}");
    }
}

#[tokio::test]
async fn a_root_commit_lists_its_submodule_as_an_added_file() {
    // Given a commit with no parent whose tree holds a file and a submodule
    let s = server().await;
    let client = alice(&s);
    let at = "ce2ed84d6f16fc1919fd6bc32be4fd65b25ae6eb";
    let tree = client
        .post(
            "repos/acme/public/git/trees",
            &json!({"tree": [
                {"path": "a.txt", "mode": "100644", "type": "blob", "content": "a\n"},
                {"path": "vendor/lib", "mode": "160000", "type": "commit", "sha": at}]}),
        )
        .await
        .json();
    let root = client
        .post(
            "repos/acme/public/git/commits",
            &json!({"message": "start", "tree": tree["sha"], "parents": []}),
        )
        .await
        .json();
    // When the commit is read
    let read = valid(
        "repos/get-commit",
        &client
            .get(&format!(
                "repos/acme/public/commits/{}",
                root["sha"].as_str().unwrap()
            ))
            .await,
    );
    // Then both entries are added files, the submodule with its subproject commit line, as
    // the raw diff of the same commit shows them
    let files = read["files"].as_array().unwrap();
    let names: Vec<&Value> = files.iter().map(|f| &f["filename"]).collect();
    assert_eq!(names, [&json!("a.txt"), &json!("vendor/lib")]);
    let module = &files[1];
    assert_eq!(module["status"], "added");
    assert_eq!(
        [
            &module["additions"],
            &module["deletions"],
            &module["changes"]
        ],
        [&json!(1), &json!(0), &json!(1)]
    );
    assert_eq!(
        module["patch"],
        format!("@@ -0,0 +1 @@\n+Subproject commit {at}")
    );
    assert_eq!(
        read["stats"],
        json!({"additions": 2, "deletions": 0, "total": 2})
    );
}

#[tokio::test]
async fn a_branch_reads_with_its_protection_and_a_missing_one_is_branch_not_found() {
    // Given
    let s = server().await;
    commit_on(&s, PUBLIC_REPO_ID, ALICE_ID, "release/v1", "r.txt");
    s.server
        .services()
        .store
        .update_quiet(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Rulesets>()
                .insert(Ruleset {
                    id,
                    node_id: node_id::entity(node_id::RULESET, id),
                    source_type: RulesetSource::Repository,
                    source_id: PUBLIC_REPO_ID,
                    repo_id: Some(PUBLIC_REPO_ID),
                    name: "releases".to_owned(),
                    target: RulesetTarget::Branch,
                    enforcement: Enforcement::Active,
                    bypass_actors: Vec::new(),
                    conditions: Some(json!({"ref_name": {
                        "include": ["refs/heads/release/*"], "exclude": []}})),
                    rules: Vec::new(),
                    created_at: Timestamp::SEED,
                    updated_at: Timestamp::SEED,
                })
                .unwrap();
            Ok(())
        })
        .unwrap();
    let client = alice(&s);
    // When
    let main = client.get("repos/acme/public/branches/main").await;
    let release = client
        .get(&format!(
            "repos/acme/public/branches/{}",
            path_escape("release/v1")
        ))
        .await;
    let missing = client.get("repos/acme/public/branches/nope").await;
    // Then
    let main = valid("repos/get-branch", &main);
    assert_eq!(main["name"], "main");
    assert_eq!(main["protected"], false);
    assert_eq!(
        main["commit"]["sha"],
        head(&s, "refs/heads/main").to_string()
    );
    let release = valid("repos/get-branch", &release);
    assert_eq!(release["name"], "release/v1");
    assert_eq!(release["protected"], true);
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.json()["message"], "Branch not found");
}

#[tokio::test]
async fn an_org_ruleset_protects_only_the_repositories_and_branches_its_conditions_name() {
    // Given
    let s = server().await;
    commit_on(&s, PUBLIC_REPO_ID, ALICE_ID, "release/v1", "r.txt");
    commit_on(&s, PUBLIC_REPO_ID, ALICE_ID, "release/v10", "r.txt");
    let org_ruleset = |id: i64, conditions: Value| Ruleset {
        id,
        node_id: node_id::entity(node_id::RULESET, id),
        source_type: RulesetSource::Organization,
        source_id: ORG_ID,
        repo_id: None,
        name: format!("org-{id}"),
        target: RulesetTarget::Branch,
        enforcement: Enforcement::Active,
        bypass_actors: Vec::new(),
        conditions: Some(conditions),
        rules: Vec::new(),
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    };
    s.server
        .services()
        .store
        .update_quiet(|tx| {
            let mut rulesets = tx.table_mut::<Rulesets>();
            rulesets
                .insert(org_ruleset(
                    9001,
                    json!({"ref_name": {"include": ["~ALL"]},
                           "repository_name": {"include": ["other"]}}),
                ))
                .unwrap();
            rulesets
                .insert(org_ruleset(
                    9002,
                    json!({"ref_name": {"include": ["refs/heads/release/v?"]},
                           "repository_name": {"include": ["public"]}}),
                ))
                .unwrap();
            Ok(())
        })
        .unwrap();
    let client = alice(&s);
    // When
    let branch = |name: &str| format!("repos/acme/public/branches/{}", path_escape(name));
    let main = client.get(&branch("main")).await.json();
    let v1 = client.get(&branch("release/v1")).await.json();
    let v10 = client.get(&branch("release/v10")).await.json();
    // Then
    assert_eq!(main["protected"], false);
    assert_eq!(v1["protected"], true);
    assert_eq!(v10["protected"], false);
}

fn document(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/../../docs/inventory/graphql/{name}.graphql",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

async fn query(s: &TestServer, token: &str, name: &str, variables: Value) -> Value {
    let answer = Graphql::new(GoGithub::new(s).with_token(token))
        .query(&document(name), &variables)
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    answer.json()
}

fn data(body: &Value) -> &Value {
    assert!(body.get("errors").is_none(), "errors: {body}");
    &body["data"]
}

fn public(extra: Value) -> Value {
    let mut vars = json!({"owner": "acme", "name": "public"});
    if let (Some(v), Value::Object(e)) = (vars.as_object_mut(), extra) {
        v.extend(e);
    }
    vars
}

fn tag_at(s: &TestServer, name: &str, target: ObjectId) {
    let services = s.server.services();
    let git = &services.git;
    services
        .store
        .update(|tx| {
            let tag = git.write_tag(
                tx,
                PUBLIC_REPO_ID,
                &Tag {
                    target,
                    target_kind: ObjectKind::Commit,
                    name: name.to_owned(),
                    tagger: Some(Signature::seed()),
                    message: name.to_owned(),
                    gpg_signature: None,
                },
            )?;
            let full = format!("refs/tags/{name}");
            git.update_ref(tx, PUBLIC_REPO_ID, ALICE_ID, &full, None, Some(tag), false)?;
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn head_default_head_and_workflows_read_refs_and_objects() {
    // Given
    let s = graphql_server().await;
    let main = head(&s, "refs/heads/main").to_string();
    let feature = head(&s, "refs/heads/feature").to_string();
    // When
    let by_ref = query(
        &s,
        ALICE_TOKEN,
        "head",
        public(json!({"ref": "refs/heads/feature"})),
    )
    .await;
    let missing = query(
        &s,
        ALICE_TOKEN,
        "head",
        public(json!({"ref": "refs/heads/nope"})),
    )
    .await;
    let default_head = query(&s, ALICE_TOKEN, "defaultHead", public(json!({}))).await;
    let workflows = query(
        &s,
        ALICE_TOKEN,
        "workflows",
        public(json!({"before": format!("{main}:README.md"),
                      "after": "feature:src/feature.txt"})),
    )
    .await;
    // Then
    assert_eq!(data(&by_ref)["repository"]["ref"]["target"]["oid"], feature);
    assert_eq!(data(&missing)["repository"]["ref"], Value::Null);
    let d = &data(&default_head)["repository"]["defaultBranchRef"];
    assert_eq!(d["name"], "main");
    assert_eq!(d["target"]["oid"], main);
    let w = &data(&workflows)["repository"];
    assert_eq!(w["before"]["oid"], at(&s, "main:README.md").id.to_string());
    assert_eq!(
        w["after"]["oid"],
        at(&s, "feature:src/feature.txt").id.to_string()
    );
}

#[tokio::test]
async fn tags_and_the_releases_probe_list_refs_under_a_prefix_and_peel_tags() {
    // Given
    let s = graphql_server().await;
    let main = head(&s, "refs/heads/main");
    let feature = head(&s, "refs/heads/feature");
    tag_at(&s, "agent/v5.0.0", main);
    tag_at(&s, "agent/v5.1.0", feature);
    let tag = head(&s, "refs/tags/agent/v5.1.0").to_string();
    // When
    let tags = query(&s, ALICE_TOKEN, "tags", public(json!({}))).await;
    let probe = query(
        &s,
        ALICE_TOKEN,
        "releasesProbe",
        public(json!({"branch": "refs/heads/main"})),
    )
    .await;
    let version_ref = query(
        &s,
        ALICE_TOKEN,
        "versionRef",
        public(json!({"r0": "refs/tags/agent/v5.1.0"})),
    )
    .await;
    let peel = query(&s, ALICE_TOKEN, "peelTags", public(json!({}))).await;
    // Then
    let t = &data(&tags)["repository"]["refs"];
    assert_eq!(t["pageInfo"]["hasNextPage"], false);
    let nodes = t["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[0]["name"], "v5.0.0");
    assert_eq!(nodes[1]["name"], "v5.1.0");
    assert_eq!(nodes[0]["target"]["target"]["oid"], main.to_string());
    assert_eq!(nodes[1]["target"]["oid"], tag);
    assert_eq!(nodes[1]["target"]["target"]["oid"], feature.to_string());
    let p = &data(&probe)["repository"];
    assert_eq!(p["refs"]["totalCount"], 2);
    assert_eq!(p["refs"]["nodes"].as_array().unwrap().len(), 1);
    assert_eq!(p["main"]["target"]["oid"], main.to_string());
    let v = &data(&version_ref)["repository"]["r0"]["target"];
    assert_eq!(v["oid"], tag);
    assert_eq!(v["target"]["oid"], feature.to_string());
    assert_eq!(data(&peel)["repository"]["t0"], Value::Null);
}

#[tokio::test]
async fn blob_and_tree_expressions_read_text_and_entries() {
    // Given
    let s = graphql_server().await;
    let feature = head(&s, "refs/heads/feature").to_string();
    // When
    let blobs = query(
        &s,
        ALICE_TOKEN,
        "versionFiles",
        public(json!({"e0": format!("{feature}:README.md"),
                      "e1": format!("{feature}:nope.md")})),
    )
    .await;
    let trees = query(
        &s,
        ALICE_TOKEN,
        "holdsFiles",
        public(json!({"e0": format!("{feature}:"), "e1": format!("{feature}:src")})),
    )
    .await;
    let unknown = query(&s, ALICE_TOKEN, "filesAt", public(json!({}))).await;
    // Then
    let b = &data(&blobs)["repository"];
    assert_eq!(b["f0"]["text"], "# public\n");
    assert_eq!(b["f0"]["isTruncated"], false);
    assert_eq!(b["f1"], Value::Null);
    let t = &data(&trees)["repository"];
    assert_eq!(
        t["t0"]["entries"],
        json!([{"name": "README.md", "mode": 33188}, {"name": "src", "mode": 16384}])
    );
    assert_eq!(
        t["t1"]["entries"],
        json!([{"name": "feature.txt", "mode": 33188}])
    );
    let u = &data(&unknown)["repository"];
    assert_eq!(u["t0"], Value::Null);
    assert_eq!(u["t1"], Value::Null);
}

#[tokio::test]
async fn blob_text_stops_at_the_last_whole_character_within_512000_bytes() {
    // Given
    let s = graphql_server().await;
    let client = alice(&s);
    let whole = "a".repeat(512_000);
    let cut = format!("a{}", "é".repeat(256_000));
    let mut oids = Vec::new();
    for content in [&whole, &cut] {
        let made = client
            .post(
                "repos/acme/public/git/blobs",
                &json!({"content": content, "encoding": "utf-8"}),
            )
            .await;
        oids.push(made.json()["sha"].as_str().unwrap().to_owned());
    }
    let doc = "query($owner: String!, $name: String!, $a: GitObjectID!, $b: GitObjectID!) {
        repository(owner: $owner, name: $name) {
            a: object(oid: $a) { ... on Blob { text isTruncated byteSize } }
            b: object(oid: $b) { ... on Blob { text isTruncated byteSize } }
        } }";
    // When
    let answer = Graphql::new(alice(&s))
        .query(doc, &public(json!({"a": oids[0], "b": oids[1]})))
        .await
        .json();
    // Then
    let r = &data(&answer)["repository"];
    assert_eq!(
        r["a"],
        json!({"text": whole, "isTruncated": false, "byteSize": 512_000})
    );
    let expected = format!("a{}", "é".repeat(255_999));
    assert_eq!(
        r["b"],
        json!({"text": expected, "isTruncated": true, "byteSize": 512_001})
    );
}

#[tokio::test]
async fn create_commit_on_branch_writes_a_signed_commit_on_the_expected_head_only() {
    // Given
    let s = graphql_server().await;
    let main = head(&s, "refs/heads/main");
    let input = |expected: &str| {
        json!({"input": {
            "branch": {"repositoryNameWithOwner": "acme/public", "branchName": "main"},
            "expectedHeadOid": expected,
            "message": {"headline": "add a", "body": "why"},
            "fileChanges": {"additions": [{"path": "a.txt", "contents": "YQo="}],
                            "deletions": [{"path": "README.md"}]}
        }})
    };
    // When
    let made = query(&s, ALICE_TOKEN, "createCommit", input(&main.to_string())).await;
    let new_head = head(&s, "refs/heads/main").to_string();
    let stale = query(&s, ALICE_TOKEN, "createCommit", input(&main.to_string())).await;
    let denied = query(&s, BOB_TOKEN, "createCommit", input(&new_head)).await;
    // Then
    let c = &data(&made)["createCommitOnBranch"]["commit"];
    assert_eq!(c["oid"], new_head);
    assert_eq!(c["signature"]["state"], "VALID");
    let tree = at(&s, &format!("{new_head}:"));
    assert_eq!(c["tree"]["oid"], tree.id.to_string());
    let ObjectData::Tree(entries) = tree.data else {
        panic!("{new_head}: is not a tree");
    };
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["a.txt"]);
    let ObjectData::Commit(commit) = at(&s, &new_head).data else {
        panic!("{new_head} is not a commit");
    };
    assert_eq!(commit.message, "add a\n\nwhy");
    assert_eq!(commit.parents, [main]);
    assert!(stale.get("errors").is_some(), "{stale}");
    assert!(denied.get("errors").is_some(), "{denied}");
    assert_eq!(head(&s, "refs/heads/main").to_string(), new_head);
}

#[tokio::test]
async fn update_refs_moves_every_ref_or_none() {
    // Given
    let s = graphql_server().await;
    let main = head(&s, "refs/heads/main").to_string();
    let feature = head(&s, "refs/heads/feature").to_string();
    let repository_id = s
        .server
        .services()
        .store
        .view(|tx| {
            Ok(tx
                .table::<Repos>()
                .get(PUBLIC_REPO_ID)
                .map(|r| r.node_id.clone()))
        })
        .unwrap()
        .unwrap();
    let input = |updates: Value| {
        json!({"input": {"repositoryId": repository_id, "refUpdates": updates,
                         "clientMutationId": "c1"}})
    };
    let move_develop = json!({"name": "refs/heads/develop", "beforeOid": main, "afterOid": feature, "force": false});
    // When
    let stale = query(
        &s,
        ALICE_TOKEN,
        "updateRefs",
        input(json!([move_develop,
            {"name": "refs/heads/feature", "beforeOid": main, "afterOid": main, "force": true}])),
    )
    .await;
    let denied = query(&s, BOB_TOKEN, "updateRefs", input(json!([move_develop]))).await;
    let develop_after_failures = head(&s, "refs/heads/develop").to_string();
    let moved = query(
        &s,
        ALICE_TOKEN,
        "updateRefs",
        input(json!([move_develop,
            {"name": "refs/heads/made", "beforeOid": ZERO_OID, "afterOid": main}])),
    )
    .await;
    // Then
    assert!(stale.get("errors").is_some(), "{stale}");
    assert!(denied.get("errors").is_some(), "{denied}");
    assert_eq!(develop_after_failures, main);
    assert_eq!(data(&moved)["updateRefs"]["clientMutationId"], "c1");
    assert_eq!(head(&s, "refs/heads/develop").to_string(), feature);
    assert_eq!(head(&s, "refs/heads/made").to_string(), main);
}

#[tokio::test]
async fn a_repeated_query_parameter_takes_its_last_value_as_github_does() {
    // Given a branch of two commits, as cli/cli lists answer per_page=1&per_page=3 with 3 items
    let s = server().await;
    let client = alice(&s);
    let feature = head(&s, "refs/heads/feature").to_string();
    let main = head(&s, "refs/heads/main").to_string();
    // When
    let wide_last = client
        .get("repos/acme/public/commits?per_page=1&per_page=2&sha=main&sha=feature")
        .await;
    let narrow_last = client
        .get("repos/acme/public/commits?per_page=2&per_page=1&sha=feature&sha=main")
        .await;
    // Then
    assert_eq!(
        shas("repos/list-commits", &wide_last),
        [feature.as_str(), main.as_str()]
    );
    assert_eq!(shas("repos/list-commits", &narrow_last), [main.as_str()]);
}
