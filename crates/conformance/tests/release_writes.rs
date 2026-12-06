use std::sync::Arc;

use http::header::{CONTENT_TYPE, HeaderValue};
use http::{HeaderMap, Method, StatusCode};
use hubdouble_git::{EntryMode, FileChange, ObjectId, ObjectKind, Signature, Tag};
use hubdouble_model::{
    Access, ApiError, Clock, Issue, IssueState, Pull, PullRef, Timestamp, Token, TokenKind, node_id,
};
use hubdouble_store::{Deleted, Issues, ReleaseAssets, Releases, Repos, Tokens};
use hubdouble_testkit::fixture::{
    ALICE_ID, ALICE_TOKEN, APP_ID, APP_PUBLIC_KEY, BOB_ID, CAROL_ID, INSTALLATION_ID,
    PUBLIC_REPO_ID, WEBHOOK_SECRET, WEBHOOK_URL_ENV,
};
use hubdouble_testkit::{Answer, Delivery, GoGithub, TestServer, validate};
use serde_json::{Value, json};

const RELEASES: &str = "repos/acme/public/releases";

async fn start(entries: Vec<Value>) -> TestServer {
    entries
        .into_iter()
        .fold(
            TestServer::builder()
                .register(hubdouble_api_repos::register)
                .fixture(),
            hubdouble_testkit::Builder::entry,
        )
        .start()
        .await
}

fn alice(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(ALICE_TOKEN)
}

fn installation(server: &TestServer, token: &str, permissions: &[(&str, Access)]) -> GoGithub {
    installation_of(server, (APP_ID, INSTALLATION_ID), token, permissions)
}

fn installation_of(
    server: &TestServer,
    (app_id, installation_id): (i64, i64),
    token: &str,
    permissions: &[(&str, Access)],
) -> GoGithub {
    let now = server.clock.now();
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: token.to_owned(),
                kind: TokenKind::Installation,
                app_id: Some(app_id),
                installation_id: Some(installation_id),
                user_id: None,
                repo_ids: None,
                permissions: permissions
                    .iter()
                    .map(|(name, access)| ((*name).to_owned(), *access))
                    .collect(),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: now,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("insert the token: {e:?}"));
    GoGithub::new(server).with_token(token)
}

fn watcher() -> Vec<Value> {
    vec![
        json!({"kind": "app", "id": 4002, "slug": "watcher", "owner": "acme",
               "public_key": APP_PUBLIC_KEY,
               "webhook": {"url": format!("{{{{env \"{WEBHOOK_URL_ENV}\"}}}}"),
                           "secret": WEBHOOK_SECRET},
               "permissions": {"contents": "read", "metadata": "read"},
               "events": ["release", "create", "push"]}),
        json!({"kind": "installation", "id": 5002, "app": "watcher", "account": "acme",
               "repository_selection": "all"}),
    ]
}

async fn drained(server: &TestServer) -> Vec<Delivery> {
    let drained = server.admin(Method::POST, "hooks/drain", None).await;
    assert_eq!(drained.status, StatusCode::NO_CONTENT);
    server.receiver.received().await
}

fn watched(deliveries: &[Delivery]) -> Vec<&Delivery> {
    deliveries
        .iter()
        .filter(|d| d.header("x-github-hook-id") == "4002")
        .collect()
}

fn release_actions(deliveries: &[Delivery]) -> Vec<String> {
    watched(deliveries)
        .into_iter()
        .filter(|d| d.header("x-github-event") == "release")
        .map(|d| d.json()["action"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn delivered(deliveries: &[Delivery], event: &str, action: Option<&str>) -> Value {
    let found = watched(deliveries)
        .into_iter()
        .find(|d| d.header("x-github-event") == event && d.json()["action"] == json!(action))
        .unwrap_or_else(|| panic!("no {event}.{action:?} delivery"));
    let payload = found.json();
    if event == "release"
        && let Err(e) = validate::openapi_response("repos/get-release", 200, &payload["release"])
    {
        panic!("{event}.{action:?} release: {e:?}");
    }
    if let Err(e) = validate::webhook_payload(event, action, &payload) {
        panic!("{event}.{action:?}: {e:?}");
    }
    payload
}

fn tag_target(server: &TestServer, tag: &str) -> Option<ObjectId> {
    let services = server.server.services();
    services
        .store
        .view(|tx| {
            Ok(services
                .git
                .resolve_ref(tx, PUBLIC_REPO_ID, &format!("refs/tags/{tag}"))
                .ok()
                .and_then(|id| services.git.peel_to_commit(tx, PUBLIC_REPO_ID, id).ok()))
        })
        .unwrap_or_else(|e| panic!("{e:?}"))
}

fn branch_tip(server: &TestServer, branch: &str) -> ObjectId {
    let services = server.server.services();
    services
        .store
        .view(|tx| {
            Ok(services
                .git
                .resolve_ref(tx, PUBLIC_REPO_ID, &format!("refs/heads/{branch}")))
        })
        .unwrap_or_else(|e| panic!("{e:?}"))
        .unwrap_or_else(|e| panic!("{branch}: {e:?}"))
}

fn errors(answer: &Answer) -> Vec<(String, String, String)> {
    answer.json()["errors"]
        .as_array()
        .unwrap_or_else(|| panic!("no errors in {}", answer.json()))
        .iter()
        .map(|e| {
            let text = |k: &str| e[k].as_str().unwrap_or_default().to_owned();
            (text("field"), text("code"), text("message"))
        })
        .collect()
}

async fn create(server: &TestServer, body: &Value) -> Value {
    let answer = alice(server).post(RELEASES, body).await;
    assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.json());
    answer.json()
}

#[tokio::test]
async fn a_published_release_makes_its_tag_at_the_target_and_sends_created_published_released() {
    // Given the feature branch, one commit ahead of main, and an App that watches releases
    let server = start(watcher()).await;
    let feature = branch_tip(&server, "feature");

    // When alice creates a release whose tag does not exist yet
    let answer = alice(&server)
        .post(
            RELEASES,
            &json!({"tag_name": "v2.0.0", "target_commitish": "feature",
                    "name": "Two", "body": "notes"}),
        )
        .await;
    let got = drained(&server).await;

    // Then the release is published at a new tag on the target, with GitHub's events
    assert_eq!(answer.status, StatusCode::CREATED);
    let release = answer.json();
    assert_eq!(answer.header("location"), release["url"].as_str().unwrap());
    assert_eq!(release["tag_name"], json!("v2.0.0"));
    assert_eq!(release["target_commitish"], json!("feature"));
    assert_eq!(release["draft"], json!(false));
    assert_eq!(release["author"]["login"], json!("alice"));
    assert!(release["published_at"].is_string());
    assert_eq!(
        release["upload_url"],
        json!(format!(
            "{}/repos/acme/public/releases/{}/assets{{?name,label}}",
            server.base, release["id"]
        ))
    );
    assert_eq!(tag_target(&server, "v2.0.0"), Some(feature));
    assert_eq!(
        release_actions(&got),
        vec!["created", "published", "released"]
    );
    for action in ["created", "published", "released"] {
        let payload = delivered(&got, "release", Some(action));
        assert_eq!(payload["release"]["id"], release["id"]);
        assert_eq!(payload["release"]["tag_name"], json!("v2.0.0"));
    }
    assert_eq!(delivered(&got, "create", None)["ref_type"], json!("tag"));
    assert_eq!(
        delivered(&got, "push", None)["ref"],
        json!("refs/tags/v2.0.0")
    );
}

#[tokio::test]
async fn a_draft_stays_hidden_and_tagless_until_an_update_publishes_it() {
    // Given an App that watches releases
    let server = start(watcher()).await;
    installation(
        &server,
        "ghs_r100000000000000000000000000000000a1",
        &[("contents", Access::Read), ("metadata", Access::Read)],
    );
    let reader = GoGithub::new(&server).with_token("ghs_r100000000000000000000000000000000a1");

    // When alice creates a draft prerelease
    let draft = create(
        &server,
        &json!({"tag_name": "v3.0.0-rc.1", "name": "Three", "body": "candidate",
                "draft": true, "prerelease": true}),
    )
    .await;
    let path = format!("{RELEASES}/{}", draft["id"]);
    let as_reader = reader.get(&path).await;
    let anonymous = GoGithub::new(&server).get(&path).await;
    let as_writer = alice(&server).get(&path).await;
    let latest_of_draft = alice(&server).get(&format!("{RELEASES}/latest")).await;
    let created = drained(&server).await;

    // Then readers do not see it, it makes no tag, and no release is the latest
    assert_eq!(draft["draft"], json!(true));
    assert_eq!(draft["published_at"], Value::Null);
    let untagged = format!("{}/acme/public/releases/tag/untagged-", server.base);
    let html_url = draft["html_url"].as_str().unwrap();
    let hash = html_url
        .strip_prefix(&untagged)
        .unwrap_or_else(|| panic!("{html_url}"));
    assert_eq!(hash.len(), 20);
    assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(draft["tarball_url"], Value::Null);
    assert_eq!(draft["zipball_url"], Value::Null);
    assert_eq!(as_reader.status, StatusCode::NOT_FOUND);
    assert_eq!(anonymous.status, StatusCode::NOT_FOUND);
    assert_eq!(as_writer.status, StatusCode::OK);
    assert_eq!(as_writer.json()["id"], draft["id"]);
    assert_eq!(tag_target(&server, "v3.0.0-rc.1"), None);
    assert_eq!(latest_of_draft.status, StatusCode::NOT_FOUND);
    assert_eq!(release_actions(&created), vec!["created"]);
    delivered(&created, "release", Some("created"));

    // When alice publishes it
    let published = alice(&server)
        .call_json(Method::PATCH, &path, &json!({"draft": false}))
        .await;
    let latest_of_prerelease = reader.get(&format!("{RELEASES}/latest")).await;
    let publishing = drained(&server).await;

    // Then it gets its tag on the default branch and sends published and prereleased, and a
    // prerelease is never the latest
    assert_eq!(published.status, StatusCode::OK);
    assert!(published.json()["published_at"].is_string());
    assert_eq!(
        published.json()["html_url"],
        json!(format!(
            "{}/acme/public/releases/tag/v3.0.0-rc.1",
            server.base
        ))
    );
    assert!(published.json()["tarball_url"].is_string());
    assert_eq!(reader.get(&path).await.status, StatusCode::OK);
    assert_eq!(
        tag_target(&server, "v3.0.0-rc.1"),
        Some(branch_tip(&server, "main"))
    );
    assert_eq!(
        release_actions(&publishing),
        vec!["published", "prereleased"]
    );
    delivered(&publishing, "release", Some("published"));
    delivered(&publishing, "release", Some("prereleased"));
    assert_eq!(latest_of_prerelease.status, StatusCode::NOT_FOUND);

    // When alice turns the prerelease into a full release
    let full = alice(&server)
        .call_json(Method::PATCH, &path, &json!({"prerelease": false}))
        .await;
    let latest = reader.get(&format!("{RELEASES}/latest")).await;
    let releasing = drained(&server).await;

    // Then it is released and becomes the latest
    assert_eq!(full.status, StatusCode::OK);
    assert_eq!(release_actions(&releasing), vec!["edited", "released"]);
    delivered(&releasing, "release", Some("released"));
    assert_eq!(latest.status, StatusCode::OK);
    assert_eq!(latest.json()["id"], draft["id"]);
}

#[tokio::test]
async fn an_edit_sends_edited_unpublishing_sends_unpublished_and_a_delete_keeps_the_tag() {
    // Given a published release with an asset, and an App that watches releases
    let server = start(watcher()).await;
    let release = create(
        &server,
        &json!({"tag_name": "v2.0.0", "name": "Two", "body": "notes"}),
    )
    .await;
    let path = format!("{RELEASES}/{}", release["id"]);
    let uploaded = alice(&server)
        .call_json_headers(
            Method::POST,
            &format!("{path}/assets?name=two.tar"),
            b"bytes".to_vec(),
            headers("application/x-tar"),
        )
        .await;
    assert_eq!(uploaded.status, StatusCode::CREATED);
    drained(&server).await;

    // When alice renames it
    let renamed = alice(&server)
        .call_json(Method::PATCH, &path, &json!({"name": "Two, renamed"}))
        .await;
    let editing = drained(&server).await;

    // Then an edited event carries the old name
    assert_eq!(renamed.status, StatusCode::OK);
    assert_eq!(renamed.json()["name"], json!("Two, renamed"));
    assert_eq!(release_actions(&editing), vec!["edited"]);
    let edited = delivered(&editing, "release", Some("edited"));
    assert_eq!(edited["changes"]["name"]["from"], json!("Two"));

    // When alice moves it to another tag, and after a newer release makes it the latest again
    let moved = alice(&server)
        .call_json(Method::PATCH, &path, &json!({"tag_name": "v2.0.1"}))
        .await;
    create(
        &server,
        &json!({"tag_name": "v3.0.0", "name": "Three", "body": "newer"}),
    )
    .await;
    let marked = alice(&server)
        .call_json(Method::PATCH, &path, &json!({"make_latest": "true"}))
        .await;
    let moving = drained(&server).await;

    // Then each edit names what it changed
    assert_eq!(moved.status, StatusCode::OK);
    assert_eq!(marked.status, StatusCode::OK);
    let changes: Vec<Value> = watched(&moving)
        .into_iter()
        .filter(|d| d.header("x-github-event") == "release" && d.json()["action"] == "edited")
        .map(|d| d.json()["changes"].clone())
        .collect();
    assert_eq!(
        changes,
        vec![
            json!({"tag_name": {"from": "v2.0.0"}}),
            json!({"make_latest": {"to": true}}),
        ]
    );
    delivered(&moving, "release", Some("edited"));

    // When alice turns it back into a draft
    let unpublished = alice(&server)
        .call_json(Method::PATCH, &path, &json!({"draft": true}))
        .await;
    let unpublishing = drained(&server).await;

    // Then it is unpublished
    assert_eq!(unpublished.status, StatusCode::OK);
    assert_eq!(unpublished.json()["published_at"], Value::Null);
    assert_eq!(release_actions(&unpublishing), vec!["unpublished"]);
    let payload = delivered(&unpublishing, "release", Some("unpublished"));
    assert_eq!(payload["release"]["draft"], json!(true));

    // When alice deletes it
    let deleted = alice(&server).call(Method::DELETE, &path).await;
    let deleting = drained(&server).await;

    // Then the release and its asset are gone and the tag stays
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(release_actions(&deleting), vec!["deleted"]);
    let payload = delivered(&deleting, "release", Some("deleted"));
    assert_eq!(payload["release"]["id"], release["id"]);
    assert_eq!(
        alice(&server).get(&path).await.status,
        StatusCode::NOT_FOUND
    );
    let asset = format!("{RELEASES}/assets/{}", uploaded.json()["id"]);
    assert_eq!(
        alice(&server).get(&asset).await.status,
        StatusCode::NOT_FOUND
    );
    assert!(tag_target(&server, "v2.0.0").is_some());
}

#[tokio::test]
async fn make_latest_true_false_and_legacy_choose_the_latest_release() {
    // Given two full releases, the second created with make_latest false
    let server = start(Vec::new()).await;
    let two = create(&server, &json!({"tag_name": "v2.0.0"})).await;
    let three = create(
        &server,
        &json!({"tag_name": "v3.0.0", "make_latest": "false"}),
    )
    .await;
    let latest = || async { alice(&server).get(&format!("{RELEASES}/latest")).await };

    // When the latest is read
    let first = latest().await;

    // Then the first stays the latest
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(first.json()["id"], two["id"]);

    // When the second is made the latest
    let marked = alice(&server)
        .call_json(
            Method::PATCH,
            &format!("{RELEASES}/{}", three["id"]),
            &json!({"make_latest": "true"}),
        )
        .await;

    // Then it is the latest
    assert_eq!(marked.status, StatusCode::OK);
    assert_eq!(latest().await.json()["id"], three["id"]);

    // When a third is created with legacy, at the same time and a higher version
    let four = create(
        &server,
        &json!({"tag_name": "v4.0.0", "make_latest": "legacy"}),
    )
    .await;

    // Then the creation date and then the higher version decide
    assert_eq!(latest().await.json()["id"], four["id"]);
}

#[tokio::test]
async fn create_refuses_a_taken_tag_a_target_that_is_no_commit_and_a_malformed_tag() {
    // Given a release of v2.0.0
    let server = start(Vec::new()).await;
    create(&server, &json!({"tag_name": "v2.0.0"})).await;
    let client = alice(&server);

    // When alice creates releases that GitHub refuses
    let taken = client.post(RELEASES, &json!({"tag_name": "v2.0.0"})).await;
    let no_target = client
        .post(
            RELEASES,
            &json!({"tag_name": "v5.0.0", "target_commitish": "no-such-branch"}),
        )
        .await;
    let malformed = client.post(RELEASES, &json!({"tag_name": "v5..0"})).await;
    let draft_without_target = client
        .post(
            RELEASES,
            &json!({"tag_name": "v6.0.0", "target_commitish": "no-such-branch",
                    "draft": true}),
        )
        .await;
    let discussion = client
        .post(
            RELEASES,
            &json!({"tag_name": "v7.0.0", "discussion_category_name": "Announcements"}),
        )
        .await;
    let no_tag = client.post(RELEASES, &json!({"name": "nameless"})).await;

    // Then each is a 422 with GitHub's errors, and nothing is written
    let custom =
        |field: &str, message: &str| (field.to_owned(), "custom".to_owned(), message.to_owned());
    let bare = |field: &str, code: &str| (field.to_owned(), code.to_owned(), String::new());
    assert_eq!(taken.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(errors(&taken), vec![bare("tag_name", "already_exists")]);
    assert_eq!(no_target.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        errors(&no_target),
        vec![
            custom("tag_name", "tag_name is not a valid tag"),
            custom("", "Published releases must have a valid tag"),
            bare("target_commitish", "invalid"),
        ]
    );
    assert_eq!(malformed.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        errors(&malformed),
        vec![
            custom("tag_name", "tag_name is not a valid tag"),
            custom("tag_name", "tag_name is not well-formed"),
            custom("", "Published releases must have a valid tag"),
        ]
    );
    assert_eq!(
        draft_without_target.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        errors(&draft_without_target),
        vec![bare("target_commitish", "invalid")]
    );
    assert_eq!(discussion.status, StatusCode::NOT_FOUND);
    assert_eq!(tag_target(&server, "v7.0.0"), None);
    assert_eq!(no_tag.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(tag_target(&server, "v5.0.0"), None);
    let count = server
        .server
        .services()
        .store
        .view(|tx| Ok(tx.table::<Releases>().in_repo(PUBLIC_REPO_ID).count()))
        .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn a_body_over_125000_characters_is_a_custom_error_on_body() {
    // Given a release, and notes of 125,001 characters
    let server = start(Vec::new()).await;
    let release = create(&server, &json!({"tag_name": "v2.0.0"})).await;
    let over = "x".repeat(125_001);

    // When alice creates a release with those notes, and updates the first with them
    let created = alice(&server)
        .post(RELEASES, &json!({"tag_name": "v3.0.0", "body": over}))
        .await;
    let updated = alice(&server)
        .call_json(
            Method::PATCH,
            &format!("{RELEASES}/{}", release["id"]),
            &json!({"body": over}),
        )
        .await;

    // Then both answer GitHub's custom error on body, as intuit/auto issue 2418 quotes it
    for answer in [&created, &updated] {
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
        let error = &answer.json()["errors"][0];
        assert_eq!(error["resource"], json!("Release"));
        assert_eq!(error["field"], json!("body"));
        assert_eq!(error["code"], json!("custom"));
    }
}

#[tokio::test]
async fn an_update_refuses_a_tag_that_another_release_holds() {
    // Given two releases
    let server = start(Vec::new()).await;
    create(&server, &json!({"tag_name": "v2.0.0"})).await;
    let three = create(&server, &json!({"tag_name": "v3.0.0"})).await;

    // When the second takes the tag of the first
    let answer = alice(&server)
        .call_json(
            Method::PATCH,
            &format!("{RELEASES}/{}", three["id"]),
            &json!({"tag_name": "v2.0.0"}),
        )
        .await;

    // Then it is refused
    assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        errors(&answer),
        vec![(
            "tag_name".to_owned(),
            "already_exists".to_owned(),
            String::new()
        )]
    );
}

fn workflow_branch(server: &TestServer) -> ObjectId {
    let services = server.server.services();
    let main = branch_tip(server, "main");
    let author = Signature::seed();
    services
        .store
        .update(|tx| {
            services.git.update_ref(
                tx,
                PUBLIC_REPO_ID,
                ALICE_ID,
                "refs/heads/ci",
                None,
                Some(main),
                false,
            )?;
            services
                .git
                .commit(
                    tx,
                    PUBLIC_REPO_ID,
                    ALICE_ID,
                    "ci",
                    Some(main),
                    &[FileChange::Write {
                        path: ".github/workflows/ci.yml".to_owned(),
                        data: Arc::from(&b"on: push\n"[..]),
                        mode: EntryMode::File,
                    }],
                    "add a workflow",
                    &author,
                    &author,
                    false,
                )
                .map_err(Into::into)
        })
        .unwrap_or_else(|e| panic!("commit: {e:?}"))
}

#[tokio::test]
async fn a_tag_on_a_commit_whose_workflows_differ_needs_the_workflows_permission() {
    // Given a branch that adds a workflow, and an installation that may write contents only
    let server = start(vec![
        json!({"kind": "app", "id": 4003, "slug": "releaser", "owner": "acme",
               "public_key": APP_PUBLIC_KEY,
               "permissions": {"contents": "write", "metadata": "read"}}),
        json!({"kind": "installation", "id": 5003, "app": "releaser", "account": "acme",
               "repository_selection": "all"}),
    ])
    .await;
    let ci = workflow_branch(&server);
    let app = installation_of(
        &server,
        (4003, 5003),
        "ghs_w100000000000000000000000000000000a1",
        &[("contents", Access::Write), ("metadata", Access::Read)],
    );

    // When the installation releases that branch, and the main branch
    let refused = app
        .post(
            RELEASES,
            &json!({"tag_name": "v8.0.0", "target_commitish": "ci"}),
        )
        .await;
    let on_main = app.post(RELEASES, &json!({"tag_name": "v9.0.0"})).await;
    let by_alice = alice(&server)
        .post(
            RELEASES,
            &json!({"tag_name": "v8.0.0", "target_commitish": "ci"}),
        )
        .await;

    // Then GitHub's documented 404 refuses the first and makes no tag; the main branch, and
    // alice's token with the `workflow` scope, pass
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    assert_eq!(on_main.status, StatusCode::CREATED);
    assert_eq!(by_alice.status, StatusCode::CREATED);
    assert_eq!(tag_target(&server, "v8.0.0"), Some(ci));

    // When the installation renames alice's release, whose tag exists already
    let path = format!("{RELEASES}/{}", by_alice.json()["id"]);
    let renamed = app
        .call_json(Method::PATCH, &path, &json!({"name": "renamed"}))
        .await;

    // Then the documented check still applies to the release's target
    assert_eq!(renamed.status, StatusCode::NOT_FOUND);
    assert_eq!(alice(&server).get(&path).await.json()["name"], Value::Null);
}

fn commit_at(server: &TestServer, branch: &str, at: &str) -> ObjectId {
    let services = server.server.services();
    let main = branch_tip(server, "main");
    let mut author = Signature::seed();
    author.time = Timestamp::parse(at).unwrap_or_else(|e| panic!("{e:?}"));
    services
        .store
        .update(|tx| {
            services.git.update_ref(
                tx,
                PUBLIC_REPO_ID,
                ALICE_ID,
                &format!("refs/heads/{branch}"),
                None,
                Some(main),
                false,
            )?;
            services
                .git
                .commit(
                    tx,
                    PUBLIC_REPO_ID,
                    ALICE_ID,
                    branch,
                    Some(main),
                    &[FileChange::Write {
                        path: format!("{branch}.txt"),
                        data: Arc::from(&b"x\n"[..]),
                        mode: EntryMode::File,
                    }],
                    branch,
                    &author,
                    &author,
                    false,
                )
                .map_err(Into::into)
        })
        .unwrap_or_else(|e| panic!("commit: {e:?}"))
}

#[tokio::test]
async fn created_at_is_the_commit_date_and_orders_legacy_latest_releases() {
    // Given a commit dated in June, and the server's clock in December
    let server = start(Vec::new()).await;
    commit_at(&server, "june", "2026-06-01T00:00:00Z");
    server
        .clock
        .set(Timestamp::parse("2026-12-01T00:00:00Z").unwrap());

    // When alice releases the June commit, then a backfill on the older main commit
    let june = create(
        &server,
        &json!({"tag_name": "v2.0.0", "target_commitish": "june", "make_latest": "legacy"}),
    )
    .await;
    let backfill = create(
        &server,
        &json!({"tag_name": "v1.9.0", "make_latest": "legacy"}),
    )
    .await;
    let latest = alice(&server).get(&format!("{RELEASES}/latest")).await;

    // Then each created_at is its commit's date, as live cli/cli v2.106.0 shows, and the
    // newer commit stays the latest
    assert_eq!(june["created_at"], json!("2026-06-01T00:00:00Z"));
    assert_eq!(june["published_at"], json!("2026-12-01T00:00:00Z"));
    assert_eq!(backfill["created_at"], json!("2026-01-01T00:00:00Z"));
    assert_eq!(latest.json()["id"], june["id"]);
}

#[tokio::test]
async fn a_classic_token_without_the_workflow_scope_may_not_release_an_added_workflow() {
    // Given main with old.yml, a release branch from before it that adds ci.yml, and a
    // personal token of alice with `repo` only
    let server = start(Vec::new()).await;
    let services = server.server.services();
    let main = branch_tip(&server, "main");
    let author = Signature::seed();
    let write = |path: &str| FileChange::Write {
        path: path.to_owned(),
        data: Arc::from(&b"on: push\n"[..]),
        mode: EntryMode::File,
    };
    services
        .store
        .update(|tx| {
            let git = &services.git;
            git.commit(
                tx,
                PUBLIC_REPO_ID,
                ALICE_ID,
                "main",
                Some(main),
                &[write(".github/workflows/old.yml")],
                "add old",
                &author,
                &author,
                false,
            )?;
            git.update_ref(
                tx,
                PUBLIC_REPO_ID,
                ALICE_ID,
                "refs/heads/release",
                None,
                Some(main),
                false,
            )?;
            git.commit(
                tx,
                PUBLIC_REPO_ID,
                ALICE_ID,
                "release",
                Some(main),
                &[write(".github/workflows/ci.yml")],
                "add ci",
                &author,
                &author,
                false,
            )?;
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: "ghp_r0000000000000000000000000000000000a".to_owned(),
                kind: TokenKind::Personal,
                app_id: None,
                installation_id: None,
                user_id: Some(ALICE_ID),
                repo_ids: None,
                permissions: std::collections::BTreeMap::default(),
                scopes: vec!["repo".to_owned()],
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: server.clock.now(),
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("set up: {e:?}"));
    let scoped = GoGithub::new(&server).with_token("ghp_r0000000000000000000000000000000000a");

    // When she releases the release branch, which adds ci.yml, and develop, which only lacks
    // old.yml
    let adds = scoped
        .post(
            RELEASES,
            &json!({"tag_name": "v2.0.0", "target_commitish": "release"}),
        )
        .await;
    let lacks = scoped
        .post(
            RELEASES,
            &json!({"tag_name": "v3.0.0", "target_commitish": "develop"}),
        )
        .await;

    // Then the docs' 404 refuses the added workflow, though its own branch holds it, and the
    // missing old.yml alone needs no scope
    assert_eq!(adds.status, StatusCode::NOT_FOUND);
    assert_eq!(tag_target(&server, "v2.0.0"), None);
    assert_eq!(lacks.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_branch_behind_a_workflow_change_of_the_default_branch_needs_no_workflows_permission() {
    // Given ci.yml on main, a release branch cut there, a later change of ci.yml on main, and
    // an installation that may write contents only
    let server = start(vec![
        json!({"kind": "app", "id": 4003, "slug": "releaser", "owner": "acme",
               "public_key": APP_PUBLIC_KEY,
               "permissions": {"contents": "write", "metadata": "read"}}),
        json!({"kind": "installation", "id": 5003, "app": "releaser", "account": "acme",
               "repository_selection": "all"}),
    ])
    .await;
    let services = server.server.services();
    let author = Signature::seed();
    let ci = |text: &'static [u8]| FileChange::Write {
        path: ".github/workflows/ci.yml".to_owned(),
        data: Arc::from(text),
        mode: EntryMode::File,
    };
    services
        .store
        .update(|tx| {
            let git = &services.git;
            let main = git.resolve_ref(tx, PUBLIC_REPO_ID, "refs/heads/main")?;
            let cut = git.commit(
                tx,
                PUBLIC_REPO_ID,
                ALICE_ID,
                "main",
                Some(main),
                &[ci(b"on: push\n")],
                "add ci",
                &author,
                &author,
                false,
            )?;
            git.update_ref(
                tx,
                PUBLIC_REPO_ID,
                ALICE_ID,
                "refs/heads/releases/m1",
                None,
                Some(cut),
                false,
            )?;
            git.commit(
                tx,
                PUBLIC_REPO_ID,
                ALICE_ID,
                "main",
                Some(cut),
                &[ci(b"on: [push, pull_request]\n")],
                "bump ci",
                &author,
                &author,
                false,
            )?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("set up: {e:?}"));
    let app = installation_of(
        &server,
        (4003, 5003),
        "ghs_w300000000000000000000000000000000a3",
        &[("contents", Access::Write), ("metadata", Access::Read)],
    );

    // When the installation releases the release branch, whose ci.yml is main's older one
    let answer = app
        .post(
            RELEASES,
            &json!({"tag_name": "v1.0.1", "target_commitish": "releases/m1"}),
        )
        .await;

    // Then the branch adds no workflow of its own, as live actions/runner v2.338.1 was
    // released by github-actions[bot] from a branch behind main's codeql.yml
    assert_eq!(answer.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_release_of_an_annotated_tag_is_created_at_its_tagger_date() {
    // Given an annotated tag on main whose tagger date is after its commit's date
    let server = start(Vec::new()).await;
    let services = server.server.services();
    let main = branch_tip(&server, "main");
    let mut tagger = Signature::seed();
    tagger.time = Timestamp::parse("2026-03-01T00:00:00Z").unwrap();
    services
        .store
        .update(|tx| {
            let tag = services.git.write_tag(
                tx,
                PUBLIC_REPO_ID,
                &Tag {
                    target: main,
                    target_kind: ObjectKind::Commit,
                    name: "v3.0.0".to_owned(),
                    tagger: Some(tagger.clone()),
                    message: "three\n".to_owned(),
                    gpg_signature: None,
                },
            )?;
            services.git.update_ref(
                tx,
                PUBLIC_REPO_ID,
                ALICE_ID,
                "refs/tags/v3.0.0",
                None,
                Some(tag),
                false,
            )?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("tag: {e:?}"));

    // When alice releases it
    let release = create(&server, &json!({"tag_name": "v3.0.0"})).await;

    // Then created_at is the tagger date, as live BurntSushi/ripgrep 16.0.0 shows
    assert_eq!(release["created_at"], json!("2026-03-01T00:00:00Z"));
}

#[tokio::test]
async fn deleting_the_latest_release_never_answers_the_old_latest_as_unchanged() {
    // Given two releases, the second the latest, read once
    let server = start(Vec::new()).await;
    let one = create(&server, &json!({"tag_name": "v1.0.0"})).await;
    server.clock.advance(60);
    let two = create(&server, &json!({"tag_name": "v2.0.0"})).await;
    let client = alice(&server);
    let latest = format!("{RELEASES}/latest");
    let first = client.get(&latest).await;
    assert_eq!(first.json()["id"], two["id"]);

    // When the second is deleted a minute later
    server.clock.advance(60);
    let deleted = client
        .call(Method::DELETE, &format!("{RELEASES}/{}", two["id"]))
        .await;
    let mut since = HeaderMap::new();
    since.insert(
        "if-modified-since",
        HeaderValue::from_str(first.header("last-modified")).unwrap(),
    );
    let after = client.call_headers(Method::GET, &latest, since).await;

    // Then the first is answered as the latest, not a 304 for the deleted one
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(after.status, StatusCode::OK);
    assert_eq!(after.json()["id"], one["id"]);
}

#[tokio::test]
async fn a_release_write_takes_only_an_object_body() {
    // Given a release with an asset
    let server = start(Vec::new()).await;
    let release = create(&server, &json!({"tag_name": "v2.0.0"})).await;
    let path = format!("{RELEASES}/{}", release["id"]);
    let asset = alice(&server)
        .call_json_headers(
            Method::POST,
            &format!("{path}/assets?name=a.txt"),
            b"a".to_vec(),
            headers("text/plain"),
        )
        .await
        .json()["id"]
        .clone();
    let client = alice(&server);

    // When each write is sent a JSON array in place of its object
    let created = client
        .call_json(Method::POST, RELEASES, &json!(["v3.0.0"]))
        .await;
    let updated = client
        .call_json(Method::PATCH, &path, &json!(["v9.0.0"]))
        .await;
    let renamed = client
        .call_json(
            Method::PATCH,
            &format!("{RELEASES}/assets/{asset}"),
            &json!(["renamed.zip", "Label"]),
        )
        .await;
    let notes = client
        .call_json(
            Method::POST,
            &format!("{RELEASES}/generate-notes"),
            &json!(["v3.0.0"]),
        )
        .await;

    // Then each is refused and nothing changes
    for answer in [&created, &updated, &renamed, &notes] {
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert_eq!(client.get(&path).await.json()["tag_name"], json!("v2.0.0"));
    assert_eq!(
        client
            .get(&format!("{RELEASES}/assets/{asset}"))
            .await
            .json()["name"],
        json!("a.txt")
    );
}

#[tokio::test]
async fn a_target_that_only_lacks_a_workflow_of_the_default_branch_needs_no_workflows_permission() {
    // Given a workflow added to main after develop branched, and an installation that may
    // write contents only
    let server = start(vec![
        json!({"kind": "app", "id": 4003, "slug": "releaser", "owner": "acme",
               "public_key": APP_PUBLIC_KEY,
               "permissions": {"contents": "write", "metadata": "read"}}),
        json!({"kind": "installation", "id": 5003, "app": "releaser", "account": "acme",
               "repository_selection": "all"}),
    ])
    .await;
    let services = server.server.services();
    let main = branch_tip(&server, "main");
    let author = Signature::seed();
    services
        .store
        .update(|tx| {
            services
                .git
                .commit(
                    tx,
                    PUBLIC_REPO_ID,
                    ALICE_ID,
                    "main",
                    Some(main),
                    &[FileChange::Write {
                        path: ".github/workflows/ci.yml".to_owned(),
                        data: Arc::from(&b"on: push\n"[..]),
                        mode: EntryMode::File,
                    }],
                    "add a workflow",
                    &author,
                    &author,
                    false,
                )
                .map_err(Into::into)
        })
        .unwrap_or_else(|e| panic!("commit: {e:?}"));
    let app = installation_of(
        &server,
        (4003, 5003),
        "ghs_w200000000000000000000000000000000a2",
        &[("contents", Access::Write), ("metadata", Access::Read)],
    );

    // When the installation releases develop, which only lacks that workflow
    let answer = app
        .post(
            RELEASES,
            &json!({"tag_name": "v2.0.0", "target_commitish": "develop"}),
        )
        .await;

    // Then the docs' "adds or modifies" does not apply, and the release is made
    assert_eq!(answer.status, StatusCode::CREATED);
    assert_eq!(tag_target(&server, "v2.0.0"), Some(main));
}

#[tokio::test]
async fn an_asset_write_changes_the_last_modified_time_of_its_release() {
    // Given a release read once
    let server = start(Vec::new()).await;
    let release = create(&server, &json!({"tag_name": "v2.0.0"})).await;
    let path = format!("{RELEASES}/{}", release["id"]);
    let client = alice(&server);
    let since = |answer: &Answer| {
        let mut h = HeaderMap::new();
        h.insert(
            "if-modified-since",
            HeaderValue::from_str(answer.header("last-modified")).unwrap(),
        );
        h
    };
    let first = client.get(&path).await;

    // When an asset is uploaded a minute later
    server.clock.advance(60);
    let uploaded = client
        .call_json_headers(
            Method::POST,
            &format!("{path}/assets?name=a.txt"),
            b"a".to_vec(),
            headers("text/plain"),
        )
        .await;
    let after_upload = client.call_headers(Method::GET, &path, since(&first)).await;

    // Then the release is not answered as unchanged
    assert_eq!(uploaded.status, StatusCode::CREATED);
    assert_eq!(after_upload.status, StatusCode::OK);
    assert_eq!(after_upload.json()["assets"][0]["name"], json!("a.txt"));

    // When the asset is deleted a minute later
    server.clock.advance(60);
    let asset = format!("{RELEASES}/assets/{}", uploaded.json()["id"]);
    assert_eq!(
        client.call(Method::DELETE, &asset).await.status,
        StatusCode::NO_CONTENT
    );
    let after_delete = client
        .call_headers(Method::GET, &path, since(&after_upload))
        .await;

    // Then the release is answered again, without the asset
    assert_eq!(after_delete.status, StatusCode::OK);
    assert_eq!(after_delete.json()["assets"], json!([]));
}

#[tokio::test]
async fn a_tag_ruleset_refuses_the_tag_that_a_release_would_make() {
    // Given a ruleset that forbids creating v* tags in acme/public
    let server = start(vec![
        json!({"kind": "ruleset", "id": 8201, "repository": "acme/public", "name": "tags",
               "target": "tag", "enforcement": "active",
               "conditions": {"ref_name": {"include": ["refs/tags/v*"], "exclude": []}},
               "rules": [{"type": "creation"}]}),
    ])
    .await;

    // When alice releases a new tag, and the existing v1.0.0
    let refused = alice(&server)
        .post(RELEASES, &json!({"tag_name": "v2.0.0"}))
        .await;
    let existing = alice(&server)
        .post(RELEASES, &json!({"tag_name": "v1.0.0"}))
        .await;

    // Then the new tag breaks the rule, and a release of a tag that exists makes no tag
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(tag_target(&server, "v2.0.0"), None);
    assert_eq!(existing.status, StatusCode::CREATED);
}

fn headers(content_type: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        CONTENT_TYPE,
        HeaderValue::from_str(content_type).unwrap_or_else(|e| panic!("{e}")),
    );
    h
}

#[tokio::test]
async fn a_draft_asset_downloads_from_the_untagged_path_until_the_release_is_published() {
    // Given a draft release with one asset
    let server = start(Vec::new()).await;
    let draft = create(&server, &json!({"tag_name": "v2.0.0", "draft": true})).await;
    let path = format!("{RELEASES}/{}", draft["id"]);
    let client = alice(&server);
    let uploaded = client
        .call_json_headers(
            Method::POST,
            &format!("{path}/assets?name=app.tar.gz"),
            b"bytes".to_vec(),
            headers("application/gzip"),
        )
        .await
        .json();
    let segment = draft["html_url"]
        .as_str()
        .and_then(|u| u.rsplit('/').next())
        .unwrap()
        .to_owned();

    // When the draft and its asset list are read, and the draft is then published
    let listed = client.get(&format!("{path}/assets")).await.json();
    let read = client.get(&path).await.json();
    let published = client
        .call_json(Method::PATCH, &path, &json!({"draft": false}))
        .await
        .json();

    // Then the draft's asset URL uses its untagged- path, as GitHub writes draft asset URLs
    // (WagicProject/wagic issue 832: releases/download/untagged-4d18d2f30312a41b2e82/...),
    // and the published one uses the tag
    let draft_url = format!(
        "{}/acme/public/releases/download/{segment}/app.tar.gz",
        server.base
    );
    assert!(segment.starts_with("untagged-"));
    assert_eq!(uploaded["browser_download_url"], json!(draft_url));
    assert_eq!(listed[0]["browser_download_url"], json!(draft_url));
    assert_eq!(read["assets"][0]["browser_download_url"], json!(draft_url));
    assert_eq!(
        published["assets"][0]["browser_download_url"],
        json!(format!(
            "{}/acme/public/releases/download/v2.0.0/app.tar.gz",
            server.base
        ))
    );
}

#[tokio::test]
async fn an_admin_edit_that_moves_a_draft_to_a_newer_commit_dates_it_by_that_commit() {
    // Given v2.0.0 published through the admin API on main, and a draft v1.9.0 on main
    let server = start(Vec::new()).await;
    commit_at(&server, "june", "2026-06-01T00:00:00Z");
    let seed = |id: i64, tag: &str, draft: bool| {
        json!({"id": id, "repository": "acme/public", "tag_name": tag,
               "author": "alice", "draft": draft})
    };
    for (id, tag, draft) in [(7401, "v2.0.0", false), (7402, "v1.9.0", true)] {
        let seeded = server
            .admin(Method::POST, "release", Some(&seed(id, tag, draft)))
            .await;
        assert_eq!(seeded.status, StatusCode::CREATED);
    }

    // When an admin moves the draft to the June commit and publishes it
    let edited = server
        .admin(
            Method::PATCH,
            "releases/7402",
            Some(&json!({"target_commitish": "june", "draft": false})),
        )
        .await;
    let latest = alice(&server).get(&format!("{RELEASES}/latest")).await;

    // Then its created_at is the June commit's date, as GitHub dates a release by its
    // commit, and that newer date makes it the latest
    assert_eq!(edited.status, StatusCode::OK);
    assert_eq!(edited.json()["created_at"], json!("2026-06-01T00:00:00Z"));
    assert_eq!(latest.json()["id"], json!(7402));
}

#[tokio::test]
async fn an_admin_edit_that_changes_the_latest_release_is_not_answered_as_unchanged() {
    // Given v1.0.0 and then v2.0.0, the latest, created through REST, and the latest read once
    let server = start(Vec::new()).await;
    let one = create(&server, &json!({"tag_name": "v1.0.0"})).await;
    let two = create(&server, &json!({"tag_name": "v2.0.0"})).await;
    let client = alice(&server);
    let latest = format!("{RELEASES}/latest");
    let first = client.get(&latest).await;
    assert_eq!(first.json()["id"], two["id"]);

    // When an admin makes v2.0.0 a prerelease a minute later
    server.clock.advance(60);
    let edited = server
        .admin(
            Method::PATCH,
            &format!("releases/{}", two["id"]),
            Some(&json!({"prerelease": true})),
        )
        .await;
    let mut since = HeaderMap::new();
    since.insert(
        "if-modified-since",
        HeaderValue::from_str(first.header("last-modified")).unwrap(),
    );
    let after = client.call_headers(Method::GET, &latest, since).await;

    // Then v1.0.0 is answered as the latest, not a 304 for the release that left the place
    assert_eq!(edited.status, StatusCode::OK);
    assert_eq!(after.status, StatusCode::OK);
    assert_eq!(after.json()["id"], one["id"]);
}

#[tokio::test]
async fn a_release_that_the_admin_api_publishes_takes_the_latest_place_by_date() {
    // Given a release created through REST, which marks itself as the latest
    let server = start(Vec::new()).await;
    create(&server, &json!({"tag_name": "v1.0.0"})).await;
    commit_at(&server, "later", "2026-06-01T00:00:00Z");

    // When the admin API publishes a release on a newer commit
    let seeded = server
        .admin(
            Method::POST,
            "release",
            Some(
                &json!({"id": 7301, "repository": "acme/public", "tag_name": "v2.0.0",
                         "target_commitish": "later", "author": "alice"}),
            ),
        )
        .await;
    let latest = alice(&server).get(&format!("{RELEASES}/latest")).await;

    // Then the mark goes and the newer release is the latest, as a newly published release is
    assert_eq!(seeded.status, StatusCode::CREATED);
    assert_eq!(latest.json()["id"], json!(7301));
}

#[tokio::test]
async fn assets_list_by_name_without_case() {
    // Given a release with assets whose byte order differs from their order without case
    let server = start(Vec::new()).await;
    let release = create(&server, &json!({"tag_name": "v2.0.0"})).await;
    let assets = format!("{RELEASES}/{}/assets", release["id"]);
    let client = alice(&server);
    for name in ["SHA512-SUMS.txt", "my.file.1.zip", "checksums.txt"] {
        let answer = client
            .call_json_headers(
                Method::POST,
                &format!("{assets}?name={name}"),
                b"bytes".to_vec(),
                headers("text/plain"),
            )
            .await;
        assert_eq!(answer.status, StatusCode::CREATED);
        assert_eq!(answer.json()["label"], json!(""));
    }
    let names = |v: &Value| -> Vec<Value> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].clone())
            .collect()
    };

    // When the list and the release are read
    let listed = client.get(&assets).await.json();
    let embedded = client
        .get(&format!("{RELEASES}/{}", release["id"]))
        .await
        .json();

    // Then both show the assets by name without case, as live cli/cli and
    // godotengine/godot list them
    let order = json!(["checksums.txt", "my.file.1.zip", "SHA512-SUMS.txt"]);
    assert_eq!(json!(names(&listed)), order);
    assert_eq!(json!(names(&embedded["assets"])), order);
}

#[tokio::test]
async fn assets_upload_list_rename_and_delete() {
    // Given a draft release
    let server = start(Vec::new()).await;
    let release = create(&server, &json!({"tag_name": "v2.0.0", "draft": true})).await;
    let assets = format!("{RELEASES}/{}/assets", release["id"]);
    let client = alice(&server);

    // When alice uploads a file with a space and parentheses in its name, the same name
    // again, and a file without a name
    let uploaded = client
        .call_json_headers(
            Method::POST,
            &format!("{assets}?name=my%20file%20(1).zip&label=Mac%20binary"),
            b"PK the zip".to_vec(),
            headers("application/zip"),
        )
        .await;
    let again = client
        .call_json_headers(
            Method::POST,
            &format!("{assets}?name=my.file.1.zip"),
            b"other".to_vec(),
            headers("application/zip"),
        )
        .await;
    let nameless = client
        .call_json_headers(
            Method::POST,
            &assets,
            b"other".to_vec(),
            headers("application/zip"),
        )
        .await;
    let listed = client.get(&assets).await;

    // Then the first is stored under GitHub's renamed name, and the others are refused
    assert_eq!(uploaded.status, StatusCode::CREATED);
    let asset = uploaded.json();
    assert_eq!(asset["name"], json!("my.file.1.zip"));
    assert_eq!(asset["label"], json!("Mac binary"));
    assert_eq!(asset["content_type"], json!("application/zip"));
    assert_eq!(asset["size"], json!(10));
    assert_eq!(asset["state"], json!("uploaded"));
    assert_eq!(asset["uploader"]["login"], json!("alice"));
    assert_eq!(again.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        errors(&again),
        vec![(
            "name".to_owned(),
            "already_exists".to_owned(),
            String::new()
        )]
    );
    assert_eq!(nameless.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(listed.status, StatusCode::OK);
    let ids: Vec<Value> = listed
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].clone())
        .collect();
    assert_eq!(ids, vec![asset["id"].clone()]);

    // When alice renames and relabels it, then deletes it
    let path = format!("{RELEASES}/assets/{}", asset["id"]);
    let edited = client
        .call_json(
            Method::PATCH,
            &path,
            &json!({"name": "gh_2.0.0_macOS.zip", "label": "macOS"}),
        )
        .await;
    let deleted = client.call(Method::DELETE, &path).await;
    let after = client.get(&assets).await;

    // Then the edit answers the asset, and the list is empty after the delete
    assert_eq!(edited.status, StatusCode::OK);
    assert_eq!(edited.json()["name"], json!("gh_2.0.0_macOS.zip"));
    assert_eq!(edited.json()["label"], json!("macOS"));
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(after.json(), json!([]));
    assert_eq!(client.get(&path).await.status, StatusCode::NOT_FOUND);
}

fn merged_pull(
    server: &TestServer,
    (repo_id, number): (i64, i64),
    author: i64,
    title: &str,
    merged: ObjectId,
) {
    let now = server.clock.now();
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            let pull_id = tx.next_id();
            let side = |name: &str| PullRef {
                repo_id: Some(repo_id),
                ref_name: name.to_owned(),
                sha: merged.to_string(),
            };
            tx.table_mut::<Issues>().insert(Issue {
                id,
                node_id: node_id::entity(node_id::ISSUE, id),
                repo_id,
                number,
                title: title.to_owned(),
                body: None,
                user_id: author,
                state: IssueState::Closed,
                state_reason: None,
                locked: false,
                active_lock_reason: None,
                label_ids: Vec::new(),
                assignee_ids: Vec::new(),
                closed_by: Some(ALICE_ID),
                created_at: now,
                updated_at: now,
                closed_at: Some(now),
                last_edited_at: None,
                pull: Some(Pull {
                    id: pull_id,
                    node_id: node_id::entity(node_id::PULL_REQUEST, pull_id),
                    head: side("topic"),
                    base: side("main"),
                    draft: false,
                    merged_at: Some(now),
                    merge_commit_sha: Some(merged.to_string()),
                    merged_by: Some(ALICE_ID),
                    mergeable: None,
                    rebaseable: None,
                    maintainer_can_modify: false,
                    requested_reviewers: Vec::new(),
                    requested_teams: Vec::new(),
                }),
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("insert the pull: {e:?}"));
}

#[tokio::test]
async fn generated_notes_of_a_second_release_on_the_same_commit_start_at_the_first() {
    // Given bob's pull request merged as the feature commit, released as v2.0.0 there
    let server = start(Vec::new()).await;
    merged_pull(
        &server,
        (PUBLIC_REPO_ID, 1),
        BOB_ID,
        "Add the feature",
        branch_tip(&server, "feature"),
    );
    create(
        &server,
        &json!({"tag_name": "v2.0.0", "target_commitish": "feature"}),
    )
    .await;
    let web = format!("{}/acme/public", server.server.services().config.web_url);

    // When alice asks for the notes of v2.0.1 on the same commit, without a previous tag
    let answer = alice(&server)
        .post(
            &format!("{RELEASES}/generate-notes"),
            &json!({"tag_name": "v2.0.1", "target_commitish": "feature"}),
        )
        .await;

    // Then v2.0.0, whose tag is in the history of that commit, is the previous release, so
    // the pull request that v2.0.0 released is not listed again
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.json()["body"],
        json!(format!("**Full Changelog**: {web}/compare/v2.0.0...v2.0.1"))
    );
}

#[tokio::test]
async fn generated_notes_list_the_pulls_merged_since_the_previous_release() {
    // Given a release of v1.0.0 on main, and bob's pull request merged as the feature commit
    let server = start(Vec::new()).await;
    create(&server, &json!({"tag_name": "v1.0.0"})).await;
    merged_pull(
        &server,
        (PUBLIC_REPO_ID, 1),
        BOB_ID,
        "Add the feature",
        branch_tip(&server, "feature"),
    );
    let web = format!("{}/acme/public", server.server.services().config.web_url);

    // When alice asks for the notes of v2.0.0 on the feature branch
    let answer = alice(&server)
        .post(
            &format!("{RELEASES}/generate-notes"),
            &json!({"tag_name": "v2.0.0", "target_commitish": "feature"}),
        )
        .await;
    let unknown_previous = alice(&server)
        .post(
            &format!("{RELEASES}/generate-notes"),
            &json!({"tag_name": "v2.0.0", "previous_tag_name": "v0.0.1"}),
        )
        .await;

    // Then they hold GitHub's sections, and nothing is written
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.json()["name"], json!("v2.0.0"));
    assert_eq!(
        answer.json()["body"],
        json!(format!(
            "## What's Changed\n* Add the feature by @bob in {web}/pull/1\n\n\
             ## New Contributors\n* @bob made their first contribution in {web}/pull/1\n\n\
             **Full Changelog**: {web}/compare/v1.0.0...v2.0.0"
        ))
    );
    assert_eq!(unknown_previous.status, StatusCode::NOT_FOUND);
    assert_eq!(tag_target(&server, "v2.0.0"), None);
}

#[tokio::test]
async fn generated_notes_follow_the_release_configuration_of_the_repository() {
    // Given a repository whose release configuration puts every pull request in one category
    // and leaves out carol's, and pull requests of bob and carol merged on main
    let server = start(vec![json!({
        "kind": "repository", "id": 3101, "owner": "acme", "name": "notes",
        "visibility": "public",
        "files": {
            "README.md": "# notes\n",
            ".github/release.yml":
                "changelog:\n  exclude:\n    authors: [carol]\n  categories:\n    - title: Everything\n      labels: ['*']\n"
        }
    })])
    .await;
    let main = {
        let services = server.server.services();
        services
            .store
            .view(|tx| Ok(services.git.resolve_ref(tx, 3101, "refs/heads/main")))
            .unwrap()
            .unwrap()
    };
    merged_pull(&server, (3101, 1), BOB_ID, "Write the notes", main);
    merged_pull(&server, (3101, 2), CAROL_ID, "Fix a typo", main);
    let web = format!("{}/acme/notes", server.server.services().config.web_url);

    // When alice creates a release that generates its notes, with a body of her own
    let release = alice(&server)
        .post(
            "repos/acme/notes/releases",
            &json!({"tag_name": "v1.0.0", "body": "First.", "generate_release_notes": true}),
        )
        .await;

    // Then the notes list bob's pull request under the category, after her body
    assert_eq!(release.status, StatusCode::CREATED);
    assert_eq!(release.json()["name"], json!("v1.0.0"));
    assert_eq!(
        release.json()["body"],
        json!(format!(
            "First.\n\n\
             <!-- Release notes generated using configuration in .github/release.yml at main -->\n\n\
             ## What's Changed\n### Everything\n* Write the notes by @bob in {web}/pull/1\n\n\
             ## New Contributors\n* @bob made their first contribution in {web}/pull/1\n\n\
             **Full Changelog**: {web}/commits/v1.0.0"
        ))
    );
}

#[tokio::test]
async fn a_pull_request_outside_every_category_names_no_new_contributor() {
    // Given a configuration whose one category takes only `breaking` pull requests, and bob's
    // first pull request, without that label, merged on main
    let server = start(vec![json!({
        "kind": "repository", "id": 3102, "owner": "acme", "name": "quiet",
        "visibility": "public",
        "files": {
            "README.md": "# quiet\n",
            ".github/release.yml":
                "changelog:\n  categories:\n    - title: Breaking\n      labels: [breaking]\n"
        }
    })])
    .await;
    let main = {
        let services = server.server.services();
        services
            .store
            .view(|tx| Ok(services.git.resolve_ref(tx, 3102, "refs/heads/main")))
            .unwrap()
            .unwrap()
    };
    merged_pull(&server, (3102, 1), BOB_ID, "Tidy up", main);
    let web = format!("{}/acme/quiet", server.server.services().config.web_url);

    // When alice asks for the notes
    let answer = alice(&server)
        .post(
            "repos/acme/quiet/releases/generate-notes",
            &json!({"tag_name": "v1.0.0"}),
        )
        .await;

    // Then the pull request is left out, and so is its author as a new contributor
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.json()["body"],
        json!(format!(
            "<!-- Release notes generated using configuration in .github/release.yml at main -->\n\n\
             **Full Changelog**: {web}/commits/v1.0.0"
        ))
    );
}

#[tokio::test]
async fn every_release_route_answers_unseen_repositories_and_missing_permissions() {
    // Given a published release with an asset, and an installation with metadata only
    let server = start(Vec::new()).await;
    let release = create(&server, &json!({"tag_name": "v2.0.0"})).await;
    let id = release["id"].as_i64().unwrap();
    let asset = alice(&server)
        .call_json_headers(
            Method::POST,
            &format!("{RELEASES}/{id}/assets?name=a.txt"),
            b"a".to_vec(),
            headers("text/plain"),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let metadata = installation(
        &server,
        "ghs_m100000000000000000000000000000000a1",
        &[("metadata", Access::Read)],
    );
    let routes: Vec<(Method, String, Option<Value>)> = vec![
        (
            Method::POST,
            "releases".to_owned(),
            Some(json!({"tag_name": "v9.0.0"})),
        ),
        (Method::GET, format!("releases/{id}"), None),
        (Method::GET, "releases/latest".to_owned(), None),
        (
            Method::PATCH,
            format!("releases/{id}"),
            Some(json!({"name": "x"})),
        ),
        (
            Method::POST,
            "releases/generate-notes".to_owned(),
            Some(json!({"tag_name": "v2.0.0"})),
        ),
        (Method::GET, format!("releases/{id}/assets"), None),
        (
            Method::POST,
            format!("releases/{id}/assets?name=b.txt"),
            Some(json!({})),
        ),
        (
            Method::PATCH,
            format!("releases/assets/{asset}"),
            Some(json!({"label": "x"})),
        ),
        (Method::DELETE, format!("releases/assets/{asset}"), None),
        (Method::DELETE, format!("releases/{id}"), None),
    ];
    for (method, route, body) in routes {
        // When the route is called on a repository that does not exist, and without contents
        let send = |client: GoGithub, path: String| {
            let (method, body) = (method.clone(), body.clone());
            async move {
                match body {
                    Some(body) => client.call_json(method, &path, &body).await,
                    None => client.call(method, &path).await,
                }
            }
        };
        let unseen = send(alice(&server), format!("repos/acme/nothing/{route}")).await;
        let denied = send(metadata.clone(), format!("repos/acme/public/{route}")).await;

        // Then the first is not found and the second names the permission it lacks
        assert_eq!(unseen.status, StatusCode::NOT_FOUND, "{method} {route}");
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{method} {route}");
        assert!(
            denied
                .header("x-accepted-github-permissions")
                .contains("contents="),
            "{method} {route}"
        );
    }
}

#[tokio::test]
async fn deleting_a_repository_leaves_no_release_asset_or_latest_mark() {
    // Given a latest release with an asset
    let server = start(Vec::new()).await;
    let release = create(&server, &json!({"tag_name": "v2.0.0"})).await;
    let uploaded = alice(&server)
        .call_json_headers(
            Method::POST,
            &format!("{RELEASES}/{}/assets?name=a.txt", release["id"]),
            b"a".to_vec(),
            headers("text/plain"),
        )
        .await;
    assert_eq!(uploaded.status, StatusCode::CREATED);
    let store = &server.server.services().store;
    let marks = store
        .view(|tx| Ok(hubdouble_api_repos::kept_rows(tx, PUBLIC_REPO_ID)))
        .unwrap();
    assert!(marks > 0);

    // When the repository is deleted
    store
        .update(|tx| {
            let repo = tx
                .table::<Repos>()
                .get(PUBLIC_REPO_ID)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            tx.delete(&Deleted::Repo(repo))
        })
        .unwrap_or_else(|e| panic!("delete acme/public: {e}"));

    // Then no row of it is left
    let left = store
        .view(|tx| {
            Ok((
                tx.table::<Repos>().get(PUBLIC_REPO_ID).is_some(),
                tx.table::<Releases>().in_repo(PUBLIC_REPO_ID).count(),
                tx.table::<ReleaseAssets>().in_repo(PUBLIC_REPO_ID).count(),
                hubdouble_api_repos::kept_rows(tx, PUBLIC_REPO_ID),
            ))
        })
        .unwrap();
    assert_eq!(left, (false, 0, 0, 0));
}
