use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use hubdouble_git::{EntryMode, FileChange, Signature};
use hubdouble_testkit::fixture::{ALICE_ID, ALICE_TOKEN, PUBLIC_REPO_ID};
use hubdouble_testkit::{Answer, GoGithub, TestServer};
use serde_json::{Value, json};

async fn server() -> TestServer {
    let repo = |name: &str, files: Value| {
        json!({"kind": "repository", "owner": "acme", "name": name, "visibility": "public",
               "files": files})
    };
    TestServer::builder()
        .register(hubdouble_api_gitdata::register)
        .fixture()
        .entry(repo(
            "everywhere",
            json!({"README.md": "# Root\n\nSome *text*.\n", ".github/README.md": "# GitHub\n",
                   "docs/README.md": "# Docs\n", "docs/guide/README": "plain <text> & more\n"}),
        ))
        .entry(repo(
            "hidden",
            json!({".GitHub/ReadMe.MD": "# Hidden\n", "docs/README.md": "# Docs\n",
                   "src/a.txt": "a\n"}),
        ))
        .entry(repo(
            "documented",
            json!({"docs/README.rst": "Docs\n====\n", "a.txt": "a\n"}),
        ))
        .entry(repo("bare", json!({"a.txt": "a\n", "docs/b.txt": "b\n"})))
        .entry(
            json!({"kind": "repository", "owner": "acme", "name": "empty",
                      "visibility": "public"}),
        )
        .start()
        .await
}

fn readme(answer: &Answer) -> Value {
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.json());
    answer.json()
}

fn decoded(body: &Value) -> String {
    let text: String = body["content"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    String::from_utf8(STANDARD.decode(text).unwrap_or_default()).unwrap_or_default()
}

#[tokio::test]
async fn the_readme_is_the_root_one_then_the_github_one_then_the_docs_one() {
    // Given repositories with a README at the root, only in a .GitHub directory, and only in docs
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When each repository's README is read
    let everywhere = client.get("repos/acme/everywhere/readme").await;
    let hidden = client.get("repos/acme/hidden/readme").await;
    let documented = client.get("repos/acme/documented/readme").await;
    let bare = client.get("repos/acme/bare/readme").await;

    // Then the root wins over .github, a .github directory of any case wins over docs, and docs comes last,
    // as live alphafundbot/alphafund, AceAsin/Lavalink and HaroohiePals/MarioKartToolbox answered on 2026-12-03
    let everywhere = readme(&everywhere);
    assert_eq!(everywhere["path"], "README.md");
    assert_eq!(everywhere["name"], "README.md");
    assert_eq!(everywhere["type"], "file");
    assert_eq!(everywhere["encoding"], "base64");
    assert_eq!(decoded(&everywhere), "# Root\n\nSome *text*.\n");
    let url = everywhere["url"].as_str().unwrap_or_default();
    assert!(
        url.ends_with("/repos/acme/everywhere/contents/README.md?ref=main"),
        "{url}"
    );
    assert_eq!(readme(&hidden)["path"], ".GitHub/ReadMe.MD");
    assert_eq!(readme(&documented)["path"], "docs/README.rst");
    assert_eq!(bare.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_readme_of_a_directory_is_read_only_in_that_directory() {
    // Given README files in docs and in docs/guide, and a docs directory without one
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When the README of each directory is read
    let docs = client.get("repos/acme/everywhere/readme/docs").await;
    let guide = client
        .get("repos/acme/everywhere/readme/docs%2Fguide")
        .await;
    let empty = client.get("repos/acme/bare/readme/docs").await;
    let missing = client.get("repos/acme/everywhere/readme/nope").await;
    let slash = client.get("repos/acme/documented/readme/%2F").await;
    let double = client
        .get("repos/acme/everywhere/readme/docs%2F%2Fguide")
        .await;

    // Then each answers the file of its own directory, as live cli/cli readme/docs answered on 2026-12-03
    let docs = readme(&docs);
    assert_eq!(docs["path"], "docs/README.md");
    assert_eq!(decoded(&docs), "# Docs\n");
    assert_eq!(readme(&guide)["path"], "docs/guide/README");
    assert_eq!(empty.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.status, StatusCode::NOT_FOUND);

    // And a directory of only a slash reads as the repository README with its fallbacks, while a
    // double slash names no directory, as live HaroohiePals/MarioKartToolbox readme/%2F and
    // cli/cli readme/docs%2F%2Fprimer answered on 2026-12-05
    assert_eq!(readme(&slash)["path"], "docs/README.rst");
    assert_eq!(double.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_readme_directory_takes_one_leading_and_two_trailing_slashes() {
    // Given README files at the root and in docs
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When the directory is named with leading and trailing slashes, as live cli/cli answered on 2026-12-06
    let mut got = Vec::new();
    for (dir, wanted) in [
        ("%2Fdocs", StatusCode::OK),
        ("docs%2F%2F", StatusCode::OK),
        ("%2Fdocs%2F%2F", StatusCode::OK),
        ("%2F%2F", StatusCode::NOT_FOUND),
        ("%2F%2Fdocs", StatusCode::NOT_FOUND),
        ("docs%2F%2F%2F", StatusCode::NOT_FOUND),
        ("%2Fdocs%2F%2F%2F", StatusCode::NOT_FOUND),
    ] {
        let answer = client
            .get(&format!("repos/acme/everywhere/readme/{dir}"))
            .await;
        got.push((dir, answer.status, wanted));
    }

    // Then one leading and up to two trailing slashes name the directory, and more name none
    for (dir, status, wanted) in got {
        assert_eq!(status, wanted, "readme/{dir}");
    }
}

#[tokio::test]
async fn the_readme_is_read_at_a_ref() {
    // Given acme/public, whose README.md is on every branch
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    let main = client.get("repos/acme/public/commits/main").await.json()["sha"]
        .as_str()
        .unwrap_or_default()
        .to_owned();

    // When the README is read at a branch, a tag, five and four digits of a commit, and an unknown ref
    let at_feature = client.get("repos/acme/public/readme?ref=feature").await;
    let at_tag = client.get("repos/acme/public/readme?ref=v1.0.0").await;
    let at_prefix = client
        .get(&format!(
            "repos/acme/public/readme?ref={}",
            main[..5].to_ascii_uppercase()
        ))
        .await;
    let too_short = client
        .get(&format!("repos/acme/public/readme?ref={}", &main[..4]))
        .await;
    let unknown = client.get("repos/acme/public/readme?ref=nope").await;
    let parent = client.get("repos/acme/public/readme?ref=feature%7E1").await;
    let itself = client.get("repos/acme/public/readme?ref=feature%5E0").await;
    let peeled = client
        .get("repos/acme/public/readme?ref=v1.0.0%5E%7B%7D")
        .await;
    let as_commit = client
        .get("repos/acme/public/readme?ref=feature%5E%7Bcommit%7D")
        .await;
    let as_tree = client
        .get("repos/acme/public/readme?ref=feature%5E%7Btree%7D")
        .await;
    let past_root = client.get("repos/acme/public/readme?ref=feature%7E2").await;
    let trailing = client
        .get("repos/acme/public/readme?ref=feature%7E0%C3%A9")
        .await;
    let blank = client.get("repos/acme/public/readme?ref=").await;
    let head = client.get("repos/acme/public/readme?ref=%40").await;

    // Then the links name the ref, five digits of a commit name it while four do not, and an
    // unknown ref is 404, as live cli/cli readme?ref=v2.0.0 and BurntSushi/ripgrep readme?ref=3e85c
    // and ?ref=3e85 answered on 2026-12-03
    assert_eq!(readme(&at_prefix)["path"], "README.md");
    assert_eq!(too_short.status, StatusCode::NOT_FOUND);

    // And a ref with git's ~ and ^ suffixes names the commit they reach, as live cli/cli
    // readme?ref=trunk~1, trunk^0 and trunk~2^1 answered 200 on 2026-12-03
    assert_eq!(readme(&parent)["path"], "README.md");
    assert_eq!(readme(&itself)["path"], "README.md");
    assert_eq!(readme(&peeled)["path"], "README.md");
    assert_eq!(readme(&as_commit)["path"], "README.md");
    assert_eq!(as_tree.status, StatusCode::NOT_FOUND);
    assert_eq!(past_root.status, StatusCode::NOT_FOUND);

    // And a suffix followed by other text, and an empty ref, are 404, as live cli/cli
    // readme?ref=trunk~0é and readme?ref= answered on 2026-12-05
    assert_eq!(trailing.status, StatusCode::NOT_FOUND);
    assert_eq!(blank.status, StatusCode::NOT_FOUND);

    // And @ names HEAD, as live cli/cli readme?ref=@ answered 200 on 2026-12-05
    assert_eq!(readme(&head)["path"], "README.md");
    let at_feature = readme(&at_feature);
    let html = at_feature["html_url"].as_str().unwrap_or_default();
    assert!(
        html.ends_with("/acme/public/blob/feature/README.md"),
        "{html}"
    );
    let at_tag = readme(&at_tag);
    let url = at_tag["url"].as_str().unwrap_or_default();
    assert!(url.ends_with("/contents/README.md?ref=v1.0.0"), "{url}");
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_empty_repository_has_no_readme() {
    // Given a repository without a commit
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When its README and a directory README are read
    let root = client.get("repos/acme/empty/readme").await;
    let dir = client.get("repos/acme/empty/readme/docs").await;

    // Then each is 404 with the operation's own docs link, as live UJCU/empty-repository answered on 2026-12-03
    assert_eq!(root.status, StatusCode::NOT_FOUND);
    let docs = root.json()["documentation_url"].clone();
    assert!(
        docs.as_str()
            .unwrap_or_default()
            .ends_with("#get-a-repository-readme"),
        "{docs}"
    );
    assert_eq!(dir.status, StatusCode::NOT_FOUND);
    let docs = dir.json()["documentation_url"].clone();
    assert!(
        docs.as_str()
            .unwrap_or_default()
            .ends_with("#get-a-repository-readme-for-a-directory"),
        "{docs}"
    );
}

fn commit_on_main(s: &TestServer, changes: &[(&str, &str, EntryMode)], message: &str) {
    let services = s.server.services();
    services
        .store
        .update_quiet(|tx| {
            let main = services
                .git
                .resolve_ref(tx, PUBLIC_REPO_ID, "refs/heads/main")?;
            let changes: Vec<FileChange> = changes
                .iter()
                .map(|(path, data, mode)| FileChange::Write {
                    path: (*path).into(),
                    data: data.as_bytes().into(),
                    mode: *mode,
                })
                .collect();
            Ok(services.git.commit(
                tx,
                PUBLIC_REPO_ID,
                ALICE_ID,
                "main",
                Some(main),
                &changes,
                message,
                &Signature::seed(),
                &Signature::seed(),
                false,
            )?)
        })
        .unwrap_or_else(|e| panic!("{e}"));
}

#[tokio::test]
async fn a_readme_that_is_a_symlink_names_the_blob_it_sends() {
    // Given docs/README.md, a symlink to ../guide.md
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    commit_on_main(
        &s,
        &[
            ("guide.md", "# Guide\n", EntryMode::File),
            ("docs/README.md", "../guide.md", EntryMode::Symlink),
        ],
        "link the readme",
    );
    let guide = client
        .get("repos/acme/public/contents/guide.md")
        .await
        .json()["sha"]
        .clone();

    // When the readme of docs is read, then only the target changes and it is read again
    let before = client.get("repos/acme/public/readme/docs").await;
    commit_on_main(
        &s,
        &[("guide.md", "# Guide, changed\n", EntryMode::File)],
        "edit the guide",
    );
    let changed = client
        .get("repos/acme/public/contents/guide.md")
        .await
        .json()["sha"]
        .clone();
    let after = client.get("repos/acme/public/readme/docs").await;

    // Then the answer keeps the symlink's path but names the target's blob in sha, git_url and
    // ETag, so a change of the target alone changes them, as live vercel/next.js answers its
    // symlinked readme.md (readme sha and ETag 5784281f, the blob of packages/next/README.md, 2026-12-05)
    let before_body = readme(&before);
    assert_eq!(before_body["path"], "docs/README.md");
    assert_eq!(before_body["sha"], guide);
    let git_url = before_body["git_url"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        git_url.ends_with(guide.as_str().unwrap_or_default()),
        "{git_url}"
    );
    let etag = before.header("etag");
    assert_eq!(
        etag.trim_start_matches("W/"),
        format!("\"{}\"", guide.as_str().unwrap_or_default()),
        "{etag}"
    );
    assert_eq!(readme(&after)["sha"], changed);
    assert_ne!(before.header("etag"), after.header("etag"));
}

async fn with_accept(client: &GoGithub, path: &str, accept: &'static str) -> Answer {
    let mut headers = HeaderMap::new();
    headers.insert(http::header::ACCEPT, HeaderValue::from_static(accept));
    client.call_headers(Method::GET, path, headers).await
}

#[tokio::test]
async fn the_raw_and_html_media_types_answer_the_file_and_its_rendering() {
    // Given a Markdown README at the root and a plain one in docs/guide
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let sha = readme(&client.get("repos/acme/everywhere/readme").await)["sha"].clone();

    // When they are read with the raw and html media types, which the operations' docs name
    let raw = with_accept(
        &client,
        "repos/acme/everywhere/readme",
        "application/vnd.github.raw",
    )
    .await;
    let markdown = with_accept(
        &client,
        "repos/acme/everywhere/readme",
        "application/vnd.github.html",
    )
    .await;
    let plain = with_accept(
        &client,
        "repos/acme/everywhere/readme/docs%2Fguide",
        "application/vnd.github.html",
    )
    .await;

    // Then raw is the bytes and html GitHub's readme markup, each with the blob SHA as ETag, as
    // live cli/cli and torvalds/linux readme answered with these media types on 2026-12-03
    let etag = format!("\"{}\"", sha.as_str().unwrap_or_default());
    assert_eq!(raw.status, StatusCode::OK);
    assert_eq!(&raw.body[..], b"# Root\n\nSome *text*.\n");
    assert_eq!(raw.header("etag"), etag);
    assert_eq!(
        raw.header("content-type"),
        "application/vnd.github.raw; charset=utf-8"
    );
    assert_eq!(markdown.status, StatusCode::OK);
    assert_eq!(markdown.header("etag"), etag);
    let page = String::from_utf8_lossy(&markdown.body).into_owned();
    assert!(
        page.starts_with("<div id=\"readme\" class=\"md\" data-path=\"README.md\">"),
        "{page}"
    );
    assert!(page.contains("<em>text</em>"), "{page}");
    assert_eq!(plain.status, StatusCode::OK);
    let page = String::from_utf8_lossy(&plain.body).into_owned();
    assert!(page.contains("<div class=\"plain\">"), "{page}");
}
