#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails loudly on a broken fixture"
)]

use std::collections::BTreeMap;

use http::StatusCode;
use hubdouble_model::{Access, Clock, Token, TokenKind};
use hubdouble_store::{Installations, Tokens};
use hubdouble_testkit::fixture::{ALICE_TOKEN, APP_ID, BOB_TOKEN, INSTALLATION_ID};
use hubdouble_testkit::{Answer, GoGithub, TestServer};
use serde_json::{Value, json};

const TAGS: &str = "repos/acme/public/git/tags";
const HELLO_BLOB: &str = "ce013625030ba8dba906f756967f9e9ca394464a";
const HELLO_TREE: &str = "aaa96ced2d9a1c8e72c56b253a0e2fe78393feb7";
const ZERO_OID: &str = "0000000000000000000000000000000000000000";
const READ_TOKEN: &str = "ghs_tag_objects_contents_read";
const WRITE_TOKEN: &str = "ghs_tag_objects_contents_write";

async fn server() -> TestServer {
    let s = TestServer::builder()
        .fixture()
        .register(hubdouble_api_gitdata::register)
        .start()
        .await;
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
            for (token, access) in [(READ_TOKEN, Access::Read), (WRITE_TOKEN, Access::Write)] {
                let id = tx.next_id();
                tx.table_mut::<Tokens>().insert(Token {
                    id,
                    token: token.into(),
                    kind: TokenKind::Installation,
                    app_id: Some(APP_ID),
                    installation_id: Some(INSTALLATION_ID),
                    user_id: None,
                    repo_ids: None,
                    permissions: BTreeMap::from([("contents".to_owned(), access)]),
                    scopes: vec![],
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

async fn hello_tree(client: &GoGithub) {
    let tree = client
        .post(
            "repos/acme/public/git/trees",
            &json!({"tree": [{"path": "hello.txt", "mode": "100644", "type": "blob", "content": "hello\n"}]}),
        )
        .await;
    assert_eq!(tree.json()["sha"], HELLO_TREE);
}

fn created(answer: &Answer) -> Value {
    assert_eq!(answer.status, StatusCode::CREATED, "{:?}", answer.json());
    let body = answer.json();
    assert_eq!(answer.header("location"), body["url"].as_str().unwrap());
    body
}

#[tokio::test]
async fn a_tag_object_has_the_bytes_git_writes_and_reads_back() {
    // Given a blob and a tree that git hashes as hello.txt
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    hello_tree(&client).await;

    // When a tag object of each kind is created with a tagger, as the docs example does
    let blob_tag = client
        .post(
            TAGS,
            &json!({
                "tag": "v0.0.1",
                "message": "initial version",
                "object": HELLO_BLOB,
                "type": "blob",
                "tagger": {"name": "Monalisa Octocat", "email": "octocat@github.com", "date": "2011-06-17T14:53:35-07:00"}
            }),
        )
        .await;
    let tree_tag = client
        .post(
            TAGS,
            &json!({
                "tag": "tree-v1",
                "message": "the tree\n",
                "object": HELLO_TREE,
                "type": "tree",
                "tagger": {"name": "Monalisa Octocat", "email": "octocat@github.com", "date": "2011-06-17T21:53:35Z"}
            }),
        )
        .await;

    // Then each SHA is the one git hash-object gives for the same object, type, tag, tagger and message
    let blob_tag = created(&blob_tag);
    assert_eq!(blob_tag["sha"], "63db99e5a8248b0227d899a437736f598e2f3b1b");
    assert_eq!(blob_tag["tag"], "v0.0.1");
    assert_eq!(blob_tag["message"], "initial version");
    assert_eq!(
        blob_tag["tagger"],
        json!({"name": "Monalisa Octocat", "email": "octocat@github.com", "date": "2011-06-17T21:53:35Z"})
    );
    assert_eq!(blob_tag["object"]["type"], "blob");
    assert_eq!(blob_tag["object"]["sha"], HELLO_BLOB);
    assert!(
        blob_tag["object"]["url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/git/blobs/{HELLO_BLOB}"))
    );
    assert_eq!(
        blob_tag["verification"],
        json!({"verified": false, "reason": "unsigned", "signature": null, "payload": null, "verified_at": null})
    );
    let tree_tag = created(&tree_tag);
    assert_eq!(tree_tag["sha"], "6f5dd20b9c5a60a7da3f10782b47a4a71d6ad5dd");
    assert_eq!(tree_tag["object"]["type"], "tree");

    // And the tag reads back unchanged, without a ref that names it
    let read = client
        .get(&format!("{TAGS}/63db99e5a8248b0227d899a437736f598e2f3b1b"))
        .await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.json(), blob_tag);
    let no_ref = client.get("repos/acme/public/git/ref/tags/v0.0.1").await;
    assert_eq!(no_ref.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_empty_or_blank_message_keeps_the_line_git_writes_after_the_tagger() {
    // Given a blob that git hashes as hello.txt
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    hello_tree(&client).await;
    let tag = |message: &str| {
        json!({
            "tag": "empty",
            "message": message,
            "object": HELLO_BLOB,
            "type": "blob",
            "tagger": {"name": "Monalisa Octocat", "email": "octocat@github.com", "date": "2011-06-17T14:53:35-07:00"}
        })
    };

    // When tag objects have an empty message and a message of one newline
    let empty = client.post(TAGS, &tag("")).await;
    let newline = client.post(TAGS, &tag("\n")).await;

    // Then each SHA is the one git gives: `git tag -a -m ''` and `git hash-object -t tag`
    assert_eq!(
        created(&empty)["sha"],
        "e2415fe7ca09abf7891ad5f557433cfa9e097c07"
    );
    assert_eq!(
        created(&newline)["sha"],
        "b7b6e4be73ae57785d9f0b3d8714dd6439b40fea"
    );
}

#[tokio::test]
async fn a_tagger_name_and_email_lose_the_outer_characters_git_drops() {
    // Given a blob that git hashes as hello.txt
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    hello_tree(&client).await;
    let tag = |name: &str, email: &str| {
        json!({
            "tag": "empty",
            "message": "",
            "object": HELLO_BLOB,
            "type": "blob",
            "tagger": {"name": name, "email": email, "date": "2011-06-17T14:53:35-07:00"}
        })
    };

    // When the tagger name and email have spaces, quotes or punctuation around them, or a no-break space
    let padded = client
        .post(TAGS, &tag(" Monalisa Octocat ", "\toctocat@github.com "))
        .await;
    let quoted = client
        .post(TAGS, &tag("\"Monalisa Octocat\",", "'octocat@github.com;"))
        .await;
    let no_break = client
        .post(TAGS, &tag("Monalisa Octocat\u{a0}", "octocat@github.com"))
        .await;

    // Then each tag is the one `git tag -a -m ''` writes for the same tagger
    for answer in [&padded, &quoted] {
        let body = created(answer);
        assert_eq!(body["sha"], "e2415fe7ca09abf7891ad5f557433cfa9e097c07");
        assert_eq!(body["tagger"]["name"], "Monalisa Octocat");
        assert_eq!(body["tagger"]["email"], "octocat@github.com");
    }
    let no_break = created(&no_break);
    assert_eq!(no_break["sha"], "aabb241759472ef702272357747e5e5f8f6b156d");
    assert_eq!(no_break["tagger"]["name"], "Monalisa Octocat\u{a0}");
}

#[tokio::test]
async fn a_signature_at_the_end_of_the_message_is_the_tag_signature() {
    // Given a blob that git hashes as hello.txt, and a message that ends in an armored signature
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    hello_tree(&client).await;
    let signature = "-----BEGIN PGP SIGNATURE-----\nx\n-----END PGP SIGNATURE-----\n";
    let message = format!("v1\n{signature}");

    // When a tag object is created with that message, as `git tag -s` writes one
    let signed = client
        .post(
            TAGS,
            &json!({
                "tag": "signed",
                "message": message,
                "object": HELLO_BLOB,
                "type": "blob",
                "tagger": {"name": "Monalisa Octocat", "email": "octocat@github.com", "date": "2011-06-17T14:53:35-07:00"}
            }),
        )
        .await;

    // Then the bytes are git's, the message reads back whole, and the signature is not unsigned
    let signed = created(&signed);
    assert_eq!(signed["sha"], "7bfe4ee1f10cf6b172273f7f9ff66c46c3d3d9e4");
    assert_eq!(signed["message"], message.as_str());
    assert_eq!(signed["verification"]["verified"], false);
    assert_ne!(signed["verification"]["reason"], "unsigned");
    assert_eq!(signed["verification"]["signature"], signature);
    assert_eq!(
        signed["verification"]["payload"],
        format!(
            "object {HELLO_BLOB}\ntype blob\ntag signed\n\
             tagger Monalisa Octocat <octocat@github.com> 1308347615 -0700\n\nv1\n"
        )
    );
    let read = client
        .get(&format!("{TAGS}/7bfe4ee1f10cf6b172273f7f9ff66c46c3d3d9e4"))
        .await;
    assert_eq!(read.json(), signed);

    // And a blank line before the signature keeps its byte
    let blank = format!("\n{signature}");
    let blank_line = client
        .post(
            TAGS,
            &json!({
                "tag": "t",
                "message": blank,
                "object": HELLO_BLOB,
                "type": "blob",
                "tagger": {"name": "Monalisa Octocat", "email": "octocat@github.com", "date": "2011-06-17T14:53:35-07:00"}
            }),
        )
        .await;
    let blank_line = created(&blank_line);
    assert_eq!(
        blank_line["sha"],
        "b004acc25636b6765548c8e3385762bd865c2bfd"
    );
    assert_eq!(blank_line["message"], blank.as_str());
}

#[tokio::test]
async fn a_tag_without_a_tagger_names_the_caller_at_the_current_time() {
    // Given the commit at the tip of main
    let s = server().await;
    let user = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let app = GoGithub::new(&s).with_token(WRITE_TOKEN);
    let main = user
        .get("repos/acme/public/git/ref/heads/main")
        .await
        .json()["object"]["sha"]
        .as_str()
        .unwrap()
        .to_owned();
    let body = json!({"tag": "v2.0.0", "message": "v2.0.0", "object": main, "type": "commit"});
    s.clock.advance(86_400 * 30 + 17);

    // When a user and an installation create a tag object without a tagger, a month after the seed
    let by_user = user.post(TAGS, &body).await;
    let by_app = app.post(TAGS, &body).await;

    // Then the tagger is the caller, dated now, as GitHub names the bot of an App
    let now = s.clock.now().to_string();
    let by_user = created(&by_user);
    assert_eq!(by_user["tagger"]["name"], "Alice");
    assert_eq!(by_user["tagger"]["email"], "alice@example.com");
    assert_eq!(by_user["tagger"]["date"], now);
    assert_eq!(by_user["object"]["type"], "commit");
    assert_eq!(by_user["object"]["sha"], main.as_str());
    let by_app = created(&by_app);
    assert_eq!(by_app["tagger"]["name"], "fixture-app[bot]");
    assert!(
        by_app["tagger"]["email"]
            .as_str()
            .unwrap()
            .ends_with("+fixture-app[bot]@users.noreply.github.com")
    );
    assert_eq!(by_app["tagger"]["date"], now);
    assert_eq!(by_app["verification"]["reason"], "unsigned");
    assert_ne!(by_app["sha"], by_user["sha"]);
}

async fn refused_fields(client: &GoGithub, cases: &[(Value, Option<&str>)]) {
    for (body, field) in cases {
        let answer = client.post(TAGS, body).await;
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            answer.json()["errors"][0]["field"].as_str(),
            *field,
            "{body}"
        );
    }
}

fn tagged(tagger: Value) -> Value {
    let mut body = json!({"tag": "t", "message": "m", "object": HELLO_BLOB, "type": "blob"});
    body["tagger"] = tagger;
    body
}

#[tokio::test]
async fn a_tag_object_is_refused_for_a_bad_type_object_or_name() {
    // Given a blob that git hashes as hello.txt
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    hello_tree(&client).await;
    let tag = |object: &str, kind: &str, name: &str| json!({"tag": name, "message": "m", "object": object, "type": kind});

    // When a tag object names a type outside the enum, an absent object, a wrong kind or a bad
    // name, or its body breaks the schema
    // Then each answers 422, with the field of a value error and no field for a schema answer
    refused_fields(
        &client,
        &[
            (tag(HELLO_BLOB, "tag", "t"), None),
            (tag(ZERO_OID, "commit", "t"), Some("object")),
            (tag("not-a-sha", "commit", "t"), Some("object")),
            (tag(HELLO_BLOB, "commit", "t"), Some("type")),
            (tag(HELLO_BLOB, "blob", "a..b"), Some("tag")),
            (tag(HELLO_BLOB, "blob", ""), Some("tag")),
            (tag(HELLO_BLOB, "blob", "HEAD"), Some("tag")),
            (tag(HELLO_BLOB, "blob", "-v1"), Some("tag")),
            (json!({"tag": "t", "message": "m", "object": HELLO_BLOB}), None),
            (json!(["t", "m", HELLO_BLOB, "blob", null]), None),
            (json!({}), None),
            (json!({"tag": null, "message": "m", "object": HELLO_BLOB, "type": "blob"}), None),
            (json!({"tag": "t", "message": "m", "object": HELLO_BLOB, "type": null}), None),
            (json!({"tag": "v1", "message": 42, "type": null, "tagger": {"name": ["A"], "email": "a@example.com"}}), None),
        ],
    )
    .await;
}

#[tokio::test]
async fn a_tagger_is_refused_for_a_bad_shape_identity_or_date() {
    // Given a blob that git hashes as hello.txt
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    hello_tree(&client).await;
    let person =
        |name: &str, date: &str| json!({"name": name, "email": "a@example.com", "date": date});

    // When the tagger breaks the schema, names someone git cannot write, or dates the tag wrongly
    // Then each answers 422, on `tagger` for a value git cannot write and with no field for a
    // schema answer
    refused_fields(
        &client,
        &[
            (tagged(json!({})), None),
            (tagged(json!(null)), None),
            (tagged(json!({"email": "a@example.com"})), None),
            (
                tagged(json!({"name": null, "email": "a@example.com"})),
                None,
            ),
            (
                tagged(json!({"name": "A", "email": "a@example.com", "date": null})),
                None,
            ),
            (tagged(json!(["A", "a@example.com"])), None),
            (tagged(person("A", "yesterday")), None),
            (tagged(person("A", "2011-06-17T14:53:35+99:99")), None),
            (tagged(person("A", "2011-06-17T14:53:60Z")), None),
            (tagged(person("A", "2011-06-17t14:53:35z")), None),
            (
                tagged(json!({"name": "A <B>", "email": "a@example.com"})),
                Some("tagger"),
            ),
            (
                tagged(json!({"name": "A\u{0}B", "email": "a@example.com"})),
                Some("tagger"),
            ),
            (
                tagged(json!({"name": "\u{0}Alice", "email": "a@example.com"})),
                Some("tagger"),
            ),
            (
                tagged(json!({"name": "  ", "email": "a@example.com"})),
                Some("tagger"),
            ),
            (tagged(person("A", "2011-02-29T12:00:00Z")), Some("tagger")),
            (
                tagged(person("A", "1970-01-01T00:00:00+00:01")),
                Some("tagger"),
            ),
            (
                tagged(person("A", "9999-12-31T23:59:59-01:00")),
                Some("tagger"),
            ),
            (
                tagged(person("A", "2011-06-17T14:53:35Z\n")),
                Some("tagger"),
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn a_caller_name_with_brackets_tags_as_git_writes_the_name() {
    // Given a user whose display name holds angle brackets, with a repository of their own
    let s = TestServer::builder()
        .fixture()
        .entry(
            json!({"kind": "user", "id": 1090, "login": "dana", "name": "Dana <Ops>",
                      "email": "dana@example.com", "tokens": [{"token": "ghp_dana_tag_objects"}]}),
        )
        .entry(
            json!({"kind": "user", "id": 1091, "login": "erin", "name": "Erin\u{0}Ops",
                      "email": "erin@example.com", "tokens": [{"token": "ghp_erin_tag_objects"}]}),
        )
        .entry(
            json!({"kind": "repository", "owner": "erin", "name": "notes", "visibility": "public",
                      "files": {"README.md": "# notes\n"}}),
        )
        .entry(
            json!({"kind": "repository", "owner": "dana", "name": "notes", "visibility": "public",
                      "files": {"README.md": "# notes\n"}}),
        )
        .register(hubdouble_api_gitdata::register)
        .start()
        .await;
    let client = GoGithub::new(&s).with_token("ghp_dana_tag_objects");
    let main = client
        .get("repos/dana/notes/git/ref/heads/main")
        .await
        .json()["object"]["sha"]
        .as_str()
        .unwrap()
        .to_owned();

    // When the user creates a tag object without a tagger
    let answer = client
        .post(
            "repos/dana/notes/git/tags",
            &json!({"tag": "v1", "message": "v1", "object": main, "type": "commit"}),
        )
        .await;

    // Then the tag is made with the name git writes for that identity, without the brackets
    let body = created(&answer);
    assert_eq!(body["tag"], "v1");
    assert_eq!(body["tagger"]["name"], "Dana Ops");
    assert_eq!(body["tagger"]["email"], "dana@example.com");

    // And a name with a NUL ends there, as git reads it as a C string
    let erin = GoGithub::new(&s).with_token("ghp_erin_tag_objects");
    let erin_main = erin.get("repos/erin/notes/git/ref/heads/main").await.json()["object"]["sha"]
        .as_str()
        .unwrap()
        .to_owned();
    let answer = erin
        .post(
            "repos/erin/notes/git/tags",
            &json!({"tag": "v1", "message": "v1", "object": erin_main, "type": "commit"}),
        )
        .await;
    assert_eq!(created(&answer)["tagger"]["name"], "Erin");
}

#[tokio::test]
async fn a_seeded_tag_whose_message_ends_in_a_signature_reads_as_signed() {
    // Given a seeded annotated tag whose message ends in an armored signature
    let signature = "-----BEGIN PGP SIGNATURE-----\nx\n-----END PGP SIGNATURE-----\n";
    let message = format!("v1\n{signature}");
    let s = TestServer::builder()
        .fixture()
        .entry(
            json!({"kind": "repository", "owner": "alice", "name": "signed", "visibility": "public",
                      "files": {"README.md": "# signed\n"},
                      "tags": [{"name": "v1", "message": message}]}),
        )
        .register(hubdouble_api_gitdata::register)
        .start()
        .await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let tag = client
        .get("repos/alice/signed/git/ref/tags/v1")
        .await
        .json()["object"]["sha"]
        .as_str()
        .unwrap()
        .to_owned();

    // When the tag object is read
    let read = client
        .get(&format!("repos/alice/signed/git/tags/{tag}"))
        .await;

    // Then the message reads whole and the signature is the tag's, as GitHub reads git/git v2.47.0
    assert_eq!(read.status, StatusCode::OK);
    let read = read.json();
    assert_eq!(read["message"], message.as_str());
    assert_eq!(read["verification"]["signature"], signature);
    assert_ne!(read["verification"]["reason"], "unsigned");
}

#[tokio::test]
async fn a_body_that_is_not_json_is_a_bad_request() {
    // Given a repository the caller can write
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When a tag object and a commit are created with a body that ends inside an array
    let tag = client
        .call_bytes(http::Method::POST, TAGS, b"[".to_vec())
        .await;
    let commit = client
        .call_bytes(
            http::Method::POST,
            "repos/acme/public/git/commits",
            b"[".to_vec(),
        )
        .await;

    // Then both answer 400, as GitHub answers JSON it cannot parse
    assert_eq!(tag.status, StatusCode::BAD_REQUEST);
    assert_eq!(commit.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_tag_object_in_an_empty_repository_is_a_conflict() {
    // Given a repository of alice with no commit and no ref
    let s = TestServer::builder()
        .fixture()
        .entry(json!({"kind": "repository", "owner": "alice", "name": "empty", "visibility": "public"}))
        .register(hubdouble_api_gitdata::register)
        .start()
        .await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    assert_eq!(
        client
            .get("repos/alice/empty/git/matching-refs/")
            .await
            .json(),
        json!([])
    );

    // When a tag object of a blob SHA is created there
    let answer = client
        .post(
            "repos/alice/empty/git/tags",
            &json!({"tag": "t", "message": "m", "object": HELLO_BLOB, "type": "blob"}),
        )
        .await;

    // Then it answers 409, as live GitHub answers a tag read in an empty repository
    assert_eq!(answer.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_tag_object_needs_contents_write_on_a_repository_the_caller_sees() {
    // Given a blob that git hashes as hello.txt
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    hello_tree(&client).await;
    let body = json!({"tag": "t", "message": "m", "object": HELLO_BLOB, "type": "blob"});

    // When a token with contents read creates one, a caller names a missing repository, and
    // bob names a private repository he cannot see
    let read_only = GoGithub::new(&s)
        .with_token(READ_TOKEN)
        .post(TAGS, &body)
        .await;
    let unseen = client.post("repos/acme/absent/git/tags", &body).await;
    let hidden = GoGithub::new(&s)
        .with_token(BOB_TOKEN)
        .post("repos/acme/private/git/tags", &body)
        .await;

    // Then the first is 403 with the accepted permission and the others 404
    assert_eq!(hidden.status, StatusCode::NOT_FOUND);
    assert_eq!(read_only.status, StatusCode::FORBIDDEN);
    assert_eq!(
        read_only.header("x-accepted-github-permissions"),
        "contents=write"
    );
    assert_eq!(unseen.status, StatusCode::NOT_FOUND);
}
