#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails loudly on a broken fixture"
)]

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::{Method, StatusCode};
use hubdouble_model::{Access, Clock, Token, TokenKind};
use hubdouble_store::{Installations, Tokens};
use hubdouble_testkit::fixture::{self, ALICE_ID, ALICE_TOKEN, APP_ID, INSTALLATION_ID};
use hubdouble_testkit::{Answer, GoGithub, TestServer, contents_path};
use serde_json::{Value, json};

const APP_TOKEN: &str = "ghs_contents_writes_contents_write";
const REPO_ONLY_TOKEN: &str = "ghp_contents_writes_repo_scope_only00000";

async fn server(extra: &[Value]) -> TestServer {
    let mut builder = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .entry(
            json!({"kind": "repository", "owner": "acme", "name": "empty",
                      "visibility": "public"}),
        );
    for entry in fixture::seed().into_iter().chain(extra.iter().cloned()) {
        builder = builder.entry(entry);
    }
    let s = builder.start().await;
    let now = s.clock.now();
    s.server
        .services()
        .store
        .update_quiet(|tx| {
            let mut installation =
                (**tx.table::<Installations>().get(INSTALLATION_ID).unwrap()).clone();
            installation
                .permissions
                .insert("contents".to_owned(), Access::Write);
            tx.table_mut::<Installations>().replace(installation)?;
            let tokens = [
                (APP_TOKEN, TokenKind::Installation, vec![]),
                (
                    REPO_ONLY_TOKEN,
                    TokenKind::Personal,
                    vec!["repo".to_owned()],
                ),
            ];
            for (token, kind, scopes) in tokens {
                let id = tx.next_id();
                let installation = kind == TokenKind::Installation;
                tx.table_mut::<Tokens>().insert(Token {
                    id,
                    token: token.into(),
                    kind,
                    app_id: installation.then_some(APP_ID),
                    installation_id: installation.then_some(INSTALLATION_ID),
                    user_id: (!installation).then_some(ALICE_ID),
                    repo_ids: None,
                    permissions: if installation {
                        BTreeMap::from([("contents".to_owned(), Access::Write)])
                    } else {
                        BTreeMap::new()
                    },
                    scopes,
                    expires_at: None,
                    revoked: false,
                    owner_seeded: false,
                    created_at: now,
                })?;
            }
            Ok(())
        })
        .unwrap();
    s
}

fn file_url(repo: &str, path: &str) -> String {
    format!("repos/acme/{repo}/contents/{}", contents_path(path))
}

fn b64(text: &str) -> String {
    STANDARD.encode(text)
}

async fn put(client: &GoGithub, repo: &str, path: &str, body: &Value) -> Answer {
    client
        .call_json(Method::PUT, &file_url(repo, path), body)
        .await
}

async fn delete(client: &GoGithub, repo: &str, path: &str, body: &Value) -> Answer {
    client
        .call_json(Method::DELETE, &file_url(repo, path), body)
        .await
}

async fn read(client: &GoGithub, repo: &str, path: &str, reference: &str) -> Answer {
    client
        .get(&format!("{}?ref={reference}", file_url(repo, path)))
        .await
}

fn decoded(body: &Value) -> String {
    let text: String = body["content"]
        .as_str()
        .unwrap()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    String::from_utf8(STANDARD.decode(text).unwrap()).unwrap()
}

async fn pushes(s: &TestServer) -> Vec<Value> {
    let drained = s.admin(Method::POST, "hooks/drain", None).await;
    assert_eq!(drained.status, StatusCode::NO_CONTENT);
    s.deliveries_in_queue_order()
        .await
        .iter()
        .filter(|d| d.header("x-github-event") == "push")
        .map(|d| {
            assert!(d.signed_with(fixture::WEBHOOK_SECRET));
            d.json()
        })
        .collect()
}

#[tokio::test]
async fn creating_a_file_commits_it_on_the_default_branch_and_sends_a_push() {
    // Given acme/public, whose main holds README.md
    let s = server(&[]).await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let before = client.get("repos/acme/public/branches/main").await.json();

    // When alice creates a file without naming an author or a committer
    let created = put(
        &client,
        "public",
        "notes/hello.txt",
        &json!({"message": "my commit message", "content": b64("Hello, world\n")}),
    )
    .await;

    // Then it answers 201 with the file and the commit, which has alice as author and committer
    // and no signature, as the recorded live answer in yocaji/hamattimer issue 10 shows for a user token
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.json());
    let body = created.json();
    let content = &body["content"];
    assert_eq!(content["name"], "hello.txt");
    assert_eq!(content["path"], "notes/hello.txt");
    assert_eq!(content["type"], "file");
    assert_eq!(content["size"], 13);
    assert!(content.get("content").is_none());
    let url = content["url"].as_str().unwrap();
    assert!(
        url.ends_with("/repos/acme/public/contents/notes/hello.txt?ref=main"),
        "{url}"
    );
    let commit = &body["commit"];
    assert_eq!(commit["message"], "my commit message");
    assert_eq!(commit["author"]["name"], "Alice");
    assert_eq!(commit["author"]["email"], "alice@example.com");
    assert_eq!(commit["committer"]["name"], "Alice");
    assert_eq!(commit["committer"]["email"], "alice@example.com");
    assert_eq!(commit["verification"]["verified"], false);
    assert_eq!(commit["verification"]["reason"], "unsigned");
    assert_eq!(commit["parents"][0]["sha"], before["commit"]["sha"]);

    // And the branch holds the file, and the push names it as added
    let after = client.get("repos/acme/public/branches/main").await.json();
    assert_eq!(after["commit"]["sha"], commit["sha"]);
    let read_back = read(&client, "public", "notes/hello.txt", "main").await;
    assert_eq!(read_back.status, StatusCode::OK);
    let read_back = read_back.json();
    assert_eq!(decoded(&read_back), "Hello, world\n");
    assert_eq!(read_back["sha"], content["sha"]);
    let pushes = pushes(&s).await;
    let push = pushes
        .iter()
        .find(|p| p["ref"] == "refs/heads/main")
        .unwrap();
    assert_eq!(push["before"], before["commit"]["sha"]);
    assert_eq!(push["after"], commit["sha"]);
    assert_eq!(push["sender"]["id"], ALICE_ID);
    assert_eq!(push["commits"][0]["added"], json!(["notes/hello.txt"]));
}

#[tokio::test]
async fn updating_a_file_needs_the_sha_of_the_file_it_replaces() {
    // Given README.md on main
    let s = server(&[]).await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let current = read(&client, "public", "README.md", "main").await.json();
    let sha = current["sha"].as_str().unwrap().to_owned();
    let tip = client.get("repos/acme/public/branches/main").await.json()["commit"]["sha"].clone();

    // When it is written without a sha, with another file's sha, and with its own sha
    let without = put(
        &client,
        "public",
        "README.md",
        &json!({"message": "update", "content": b64("# new\n")}),
    )
    .await;
    let wrong = put(
        &client,
        "public",
        "README.md",
        &json!({"message": "update", "content": b64("# new\n"),
                "sha": "95b966ae1c166bd92f8ae7d1c313e738c731dfc3"}),
    )
    .await;
    let unchanged =
        client.get("repos/acme/public/branches/main").await.json()["commit"]["sha"].clone();
    let updated = put(
        &client,
        "public",
        "README.md",
        &json!({"message": "update", "content": b64("# new\n"), "sha": sha}),
    )
    .await;

    // Then a missing sha is 422 and a wrong one 409, each writing nothing, and the right one 200
    assert_eq!(without.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(wrong.status, StatusCode::CONFLICT);
    assert_eq!(unchanged, tip);
    assert_eq!(updated.status, StatusCode::OK, "{:?}", updated.json());
    let body = updated.json();
    assert_eq!(body["content"]["path"], "README.md");
    assert_ne!(body["content"]["sha"], json!(sha));
    let read_back = read(&client, "public", "README.md", "main").await.json();
    assert_eq!(decoded(&read_back), "# new\n");
}

#[tokio::test]
async fn a_write_takes_the_author_and_committer_it_names() {
    // Given acme/public
    let s = server(&[]).await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When a file is written with a committer and an author, as the docs example names them
    let written = put(
        &client,
        "public",
        "people.txt",
        &json!({"message": "people", "content": b64("x\n"),
                "committer": {"name": "Monalisa Octocat", "email": "octocat@github.com"},
                "author": {"name": "Hubot", "email": "hubot@example.com",
                           "date": "2014-11-07T22:01:45Z"}}),
    )
    .await;
    let only_committer = put(
        &client,
        "public",
        "committer.txt",
        &json!({"message": "committer", "content": b64("y\n"),
                "committer": {"name": "Monalisa Octocat", "email": "octocat@github.com"}}),
    )
    .await;

    // Then the commit has them and is not signed, and the author defaults to the committer, as the docs say
    assert_eq!(written.status, StatusCode::CREATED, "{:?}", written.json());
    let commit = written.json()["commit"].clone();
    assert_eq!(commit["author"]["name"], "Hubot");
    assert_eq!(commit["author"]["date"], "2014-11-07T22:01:45Z");
    assert_eq!(commit["committer"]["name"], "Monalisa Octocat");
    assert_eq!(commit["verification"]["reason"], "unsigned");
    let commit = only_committer.json()["commit"].clone();
    assert_eq!(commit["author"]["email"], "octocat@github.com");
    assert_eq!(commit["committer"]["email"], "octocat@github.com");
}

#[tokio::test]
async fn a_write_refuses_a_body_github_refuses() {
    // Given acme/public
    let s = server(&[]).await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When the body has content that is not Base64, no message, or a committer without an email
    let not_base64 = put(
        &client,
        "public",
        "a.txt",
        &json!({"message": "m", "content": "not base64!"}),
    )
    .await;
    let no_message = put(&client, "public", "a.txt", &json!({"content": b64("a")})).await;
    let no_email = put(
        &client,
        "public",
        "a.txt",
        &json!({"message": "m", "content": b64("a"), "committer": {"name": "x"}}),
    )
    .await;
    let delete_without_sha = delete(&client, "public", "README.md", &json!({"message": "m"})).await;

    // Then each is 422 and nothing is written
    for refused in [&not_base64, &no_message, &no_email, &delete_without_sha] {
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let absent = read(&client, "public", "a.txt", "main").await;
    assert_eq!(absent.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_branch_named_like_a_ref_is_a_branch_name() {
    // Given branches named topic and refs/heads/topic at main's tip
    let s = server(&[]).await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let main = client.get("repos/acme/public/branches/main").await.json()["commit"]["sha"].clone();
    for name in ["refs/heads/topic", "refs/heads/refs/heads/topic"] {
        let created = client
            .post(
                "repos/acme/public/git/refs",
                &json!({"ref": name, "sha": main}),
            )
            .await;
        assert_eq!(created.status, StatusCode::CREATED);
    }

    // When a file is written to the branch named refs/heads/topic, as the docs define branch as a branch name
    let written = put(
        &client,
        "public",
        "topic.txt",
        &json!({"message": "m", "content": b64("t\n"), "branch": "refs/heads/topic"}),
    )
    .await;

    // Then that branch moves and topic keeps its tip
    assert_eq!(written.status, StatusCode::CREATED, "{:?}", written.json());
    let sha = written.json()["commit"]["sha"].clone();
    let moved = client
        .get("repos/acme/public/git/ref/heads/refs/heads/topic")
        .await
        .json();
    assert_eq!(moved["object"]["sha"], sha);
    let kept = client
        .get("repos/acme/public/git/ref/heads/topic")
        .await
        .json();
    assert_eq!(kept["object"]["sha"], main);
}

#[tokio::test]
async fn a_write_goes_to_the_branch_it_names() {
    // Given acme/public with a feature branch
    let s = server(&[]).await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When a file is written to feature and to a branch that does not exist
    let on_feature = put(
        &client,
        "public",
        "on-feature.txt",
        &json!({"message": "m", "content": b64("f\n"), "branch": "feature"}),
    )
    .await;
    let missing = put(
        &client,
        "public",
        "nowhere.txt",
        &json!({"message": "m", "content": b64("n\n"), "branch": "no-such-branch"}),
    )
    .await;

    // Then feature holds the file and main does not, and the missing branch is 404
    assert_eq!(on_feature.status, StatusCode::CREATED);
    let url = on_feature.json()["content"]["url"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(url.ends_with("?ref=feature"), "{url}");
    assert_eq!(
        read(&client, "public", "on-feature.txt", "feature")
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        read(&client, "public", "on-feature.txt", "main")
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_first_file_of_an_empty_repository_makes_its_default_branch() {
    // Given a repository without a commit
    let s = server(&[]).await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When a file is created in it
    let created = put(
        &client,
        "empty",
        "README.md",
        &json!({"message": "Initial commit", "content": b64("# empty\n")}),
    )
    .await;

    // Then the commit has no parent and main points at it
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.json());
    let commit = created.json()["commit"].clone();
    assert_eq!(commit["parents"], json!([]));
    let main = client.get("repos/acme/empty/branches/main").await;
    assert_eq!(main.status, StatusCode::OK);
    assert_eq!(main.json()["commit"]["sha"], commit["sha"]);
}

#[tokio::test]
async fn deleting_a_file_commits_its_removal_and_sends_a_push() {
    // Given src/feature.txt on feature
    let s = server(&[]).await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let file = read(&client, "public", "src/feature.txt", "feature")
        .await
        .json();
    let sha = file["sha"].as_str().unwrap().to_owned();

    // When it is deleted with a wrong sha, a missing file is deleted, and it is deleted with its sha
    let wrong = delete(
        &client,
        "public",
        "src/feature.txt",
        &json!({"message": "rm", "branch": "feature",
                "sha": "95b966ae1c166bd92f8ae7d1c313e738c731dfc3"}),
    )
    .await;
    let missing = delete(
        &client,
        "public",
        "src/nothing.txt",
        &json!({"message": "rm", "branch": "feature", "sha": sha}),
    )
    .await;
    let deleted = delete(
        &client,
        "public",
        "src/feature.txt",
        &json!({"message": "rm", "branch": "feature", "sha": sha}),
    )
    .await;

    // Then the wrong sha is 409, the missing file 404, and the deletion 200 with a null content
    assert_eq!(wrong.status, StatusCode::CONFLICT);
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(deleted.status, StatusCode::OK, "{:?}", deleted.json());
    let body = deleted.json();
    assert_eq!(body["content"], Value::Null);
    assert_eq!(body["commit"]["message"], "rm");
    assert_eq!(
        read(&client, "public", "src/feature.txt", "feature")
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    // And the push of feature names the file as removed
    let pushes = pushes(&s).await;
    let push = pushes
        .iter()
        .find(|p| p["ref"] == "refs/heads/feature")
        .unwrap();
    assert_eq!(push["after"], body["commit"]["sha"]);
    assert_eq!(push["commits"][0]["removed"], json!(["src/feature.txt"]));
}

#[tokio::test]
async fn an_installation_writes_as_its_bot_with_a_web_flow_signature() {
    // Given an installation token with contents write
    let s = server(&[]).await;
    let client = GoGithub::new(&s).with_token(APP_TOKEN);

    // When it creates a file, and another one naming an author
    let created = put(
        &client,
        "public",
        "bot.txt",
        &json!({"message": "from the app", "content": b64("bot\n")}),
    )
    .await;
    let authored = put(
        &client,
        "public",
        "authored.txt",
        &json!({"message": "for hubot", "content": b64("a\n"),
                "author": {"name": "Hubot", "email": "hubot@example.com"}}),
    )
    .await;

    // Then the App's bot is the author and GitHub the signing committer, as live ayamir/nvimdots commit 0ad76fd shows (2026-12-03)
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.json());
    let commit = created.json()["commit"].clone();
    let email = commit["author"]["email"].as_str().unwrap().to_owned();
    assert!(email.ends_with("[bot]@users.noreply.github.com"), "{email}");
    assert_eq!(commit["committer"]["name"], "GitHub");
    assert_eq!(commit["verification"]["reason"], "valid");

    // And with a custom author the bot commits it unsigned, as the bot signature docs say
    // ("no custom author information, custom committer information, and no custom signature information")
    assert_eq!(
        authored.status,
        StatusCode::CREATED,
        "{:?}",
        authored.json()
    );
    let commit = authored.json()["commit"].clone();
    assert_eq!(commit["author"]["name"], "Hubot");
    let email = commit["committer"]["email"].as_str().unwrap().to_owned();
    assert!(email.ends_with("[bot]@users.noreply.github.com"), "{email}");
    assert_eq!(commit["verification"]["reason"], "unsigned");
}

#[tokio::test]
async fn a_workflow_file_needs_the_right_to_write_workflows() {
    // Given an installation without the workflows permission, a classic token without the
    // workflow scope, and alice's token with it
    let s = server(&[]).await;
    let body = json!({"message": "ci", "content": b64("on: push\n")});
    let path = ".github/workflows/ci.yml";

    // When each creates a workflow file
    let app = put(
        &GoGithub::new(&s).with_token(APP_TOKEN),
        "public",
        path,
        &body,
    )
    .await;
    let classic = put(
        &GoGithub::new(&s).with_token(REPO_ONLY_TOKEN),
        "public",
        path,
        &body,
    )
    .await;
    let alice = put(
        &GoGithub::new(&s).with_token(ALICE_TOKEN),
        "public",
        path,
        &body,
    )
    .await;

    // Then the App is 403 and the classic token 404, as GitHub answers them
    // (bluekitsune-sad/reactNativeLoginSignin issue 11, Kralizek/octosmith pull request 134), and alice writes it
    assert_eq!(app.status, StatusCode::FORBIDDEN);
    assert!(
        app.header("x-accepted-github-permissions")
            .contains("workflows=write")
    );
    assert_eq!(classic.status, StatusCode::NOT_FOUND);
    assert_eq!(alice.status, StatusCode::CREATED, "{:?}", alice.json());

    // And the refused writes moved nothing: main's only push is alice's commit
    let pushes = pushes(&s).await;
    let of_main: Vec<&Value> = pushes
        .iter()
        .filter(|p| p["ref"] == "refs/heads/main")
        .collect();
    assert_eq!(of_main.len(), 1);
    assert_eq!(of_main[0]["after"], alice.json()["commit"]["sha"]);
}

#[tokio::test]
async fn a_branch_rule_refuses_a_file_write_with_409() {
    // Given an active ruleset that forbids updates of main
    let s = server(&[json!({"kind": "ruleset", "repository": "acme/public", "name": "frozen",
                            "target": "branch", "enforcement": "active", "bypass_actors": [],
                            "conditions": {"ref_name": {"include": ["~DEFAULT_BRANCH"], "exclude": []}},
                            "rules": [{"type": "update"}]})])
    .await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let tip = client.get("repos/acme/public/branches/main").await.json()["commit"]["sha"].clone();

    // When a file is created on main
    let refused = put(
        &client,
        "public",
        "blocked.txt",
        &json!({"message": "m", "content": b64("b\n")}),
    )
    .await;

    // Then it is refused, main does not move, and no push is delivered
    assert_eq!(refused.status, StatusCode::CONFLICT);
    let after = client.get("repos/acme/public/branches/main").await.json()["commit"]["sha"].clone();
    assert_eq!(after, tip);
    assert_eq!(pushes(&s).await, Vec::<Value>::new());
}

#[tokio::test]
async fn a_file_is_read_at_five_digits_of_a_commit() {
    // Given main's tip
    let s = server(&[]).await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let main = client.get("repos/acme/public/commits/main").await.json()["sha"]
        .as_str()
        .unwrap()
        .to_owned();

    // When README.md is read at five digits of it in each case, and at four digits
    let five = read(&client, "public", "README.md", &main[..5]).await;
    let upper = read(
        &client,
        "public",
        "README.md",
        &main[..5].to_ascii_uppercase(),
    )
    .await;
    let four = read(&client, "public", "README.md", &main[..4]).await;

    // Then five digits name the commit in either case and four do not, as live
    // BurntSushi/ripgrep contents/README.md?ref=3e85c, ?ref=3E85C and ?ref=3e85 answered on 2026-12-03
    assert_eq!(five.status, StatusCode::OK);
    assert_eq!(decoded(&five.json()), "# public\n");
    assert_eq!(upper.status, StatusCode::OK);
    assert_eq!(four.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_links_of_a_file_escape_its_path_as_github_writes_them() {
    // Given files whose names hold a plus sign and spaces
    let s = server(&[
        json!({"kind": "repository", "owner": "acme", "name": "escapes",
                            "visibility": "public",
                            "files": {"C++.gitignore": "*.o\n", "with space/a b.txt": "x\n"}}),
    ])
    .await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When each file is read
    let plus = client.get(&file_url("escapes", "C++.gitignore")).await;
    let space = client.get(&file_url("escapes", "with space/a b.txt")).await;

    // Then the API and web links escape the path per segment and the download link keeps a plus sign,
    // as live github/gitignore C++.gitignore and microsoft/TypeScript paths with spaces answered on 2026-12-03
    assert_eq!(plus.status, StatusCode::OK);
    let plus = plus.json();
    let api = plus["url"].as_str().unwrap();
    assert!(
        api.ends_with("/repos/acme/escapes/contents/C%2B%2B.gitignore?ref=main"),
        "{api}"
    );
    assert_eq!(plus["_links"]["self"], plus["url"]);
    let html = plus["html_url"].as_str().unwrap();
    assert!(
        html.ends_with("/acme/escapes/blob/main/C%2B%2B.gitignore"),
        "{html}"
    );
    assert_eq!(plus["_links"]["html"], plus["html_url"]);
    let download = plus["download_url"].as_str().unwrap();
    assert!(download.ends_with("/main/C++.gitignore"), "{download}");
    assert_eq!(plus["path"], "C++.gitignore");

    assert_eq!(space.status, StatusCode::OK);
    let space = space.json();
    let api = space["url"].as_str().unwrap();
    assert!(
        api.ends_with("/contents/with%20space/a%20b.txt?ref=main"),
        "{api}"
    );
    let html = space["html_url"].as_str().unwrap();
    assert!(
        html.ends_with("/blob/main/with%20space/a%20b.txt"),
        "{html}"
    );
    let download = space["download_url"].as_str().unwrap();
    assert!(
        download.ends_with("/main/with%20space/a%20b.txt"),
        "{download}"
    );
}
