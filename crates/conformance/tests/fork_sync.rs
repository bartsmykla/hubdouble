use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::{Method, StatusCode};
use hubdouble_testkit::fixture::{self, ALICE_ID, ALICE_TOKEN, WEBHOOK_SECRET};
use hubdouble_testkit::{Answer, GoGithub, TestServer, contents_path};
use serde_json::{Value, json};

async fn server() -> TestServer {
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for entry in fixture::seed() {
        builder = builder.entry(entry);
    }
    builder
        .entry(
            json!({"kind": "repository", "owner": "alice", "name": "public",
                      "visibility": "public", "fork_of": "acme/public"}),
        )
        .entry(
            json!({"kind": "installation", "id": 5200, "app": fixture::APP_SLUG,
                      "account": "alice", "repository_selection": "all",
                      "permissions": {"contents": "read", "metadata": "read"}}),
        )
        .start()
        .await
}

async fn sync(client: &GoGithub, repo: &str, body: &Value) -> Answer {
    client
        .post(&format!("repos/{repo}/merge-upstream"), body)
        .await
}

async fn write(client: &GoGithub, repo: &str, path: &str, text: &str) {
    let written = client
        .call_json(
            Method::PUT,
            &format!("repos/{repo}/contents/{}", contents_path(path)),
            &json!({"message": format!("write {path}"), "content": STANDARD.encode(text)}),
        )
        .await;
    assert_eq!(written.status, StatusCode::CREATED, "{:?}", written.json());
}

async fn main_tip(client: &GoGithub, repo: &str) -> Value {
    client
        .get(&format!("repos/{repo}/branches/main"))
        .await
        .json()["commit"]["sha"]
        .clone()
}

#[tokio::test]
async fn a_fork_that_holds_its_upstream_branch_merges_nothing() {
    // Given alice's fork of acme/public, at the same main
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let before = main_tip(&client, "alice/public").await;

    // When main is synced
    let synced = sync(&client, "alice/public", &json!({"branch": "main"})).await;

    // Then the merge type is none, the base branch names the upstream owner and main does not move
    assert_eq!(synced.status, StatusCode::OK, "{:?}", synced.json());
    let body = synced.json();
    assert_eq!(body["merge_type"], "none");
    assert_eq!(body["base_branch"], "acme:main");
    assert_eq!(main_tip(&client, "alice/public").await, before);
}

#[tokio::test]
async fn a_fork_behind_its_upstream_fast_forwards_and_sends_a_push() {
    // Given a commit on acme/public main that alice's fork lacks
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let before = main_tip(&client, "alice/public").await;
    write(&client, "acme/public", "upstream.txt", "up\n").await;
    let upstream = main_tip(&client, "acme/public").await;

    // When main is synced
    let synced = sync(&client, "alice/public", &json!({"branch": "main"})).await;

    // Then main fast-forwards to the upstream tip, as cli/cli issue 4907 quotes the live answer
    assert_eq!(synced.status, StatusCode::OK, "{:?}", synced.json());
    let body = synced.json();
    assert_eq!(body["merge_type"], "fast-forward");
    assert_eq!(body["base_branch"], "acme:main");
    assert_eq!(main_tip(&client, "alice/public").await, upstream);

    // And the fork's installation gets the push of main
    let drained = s.admin(Method::POST, "hooks/drain", None).await;
    assert_eq!(drained.status, StatusCode::NO_CONTENT);
    let deliveries = s.deliveries_in_queue_order().await;
    let push = deliveries
        .iter()
        .filter(|d| d.header("x-github-event") == "push")
        .map(|d| {
            assert!(d.signed_with(WEBHOOK_SECRET));
            d.json()
        })
        .find(|p| p["repository"]["full_name"] == "alice/public")
        .unwrap_or_else(|| panic!("no push of the fork"));
    assert_eq!(push["ref"], "refs/heads/main");
    assert_eq!(push["before"], before);
    assert_eq!(push["after"], upstream);
    assert_eq!(push["forced"], false);
    assert_eq!(push["sender"]["id"], ALICE_ID);
    assert_eq!(push["installation"]["id"], 5200);
}

#[tokio::test]
async fn a_fork_that_diverged_gets_a_merge_commit() {
    // Given a commit on each main, touching different files
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    write(&client, "acme/public", "upstream.txt", "up\n").await;
    write(&client, "alice/public", "fork.txt", "fork\n").await;
    let ours = main_tip(&client, "alice/public").await;
    let theirs = main_tip(&client, "acme/public").await;

    // When main is synced
    let synced = sync(&client, "alice/public", &json!({"branch": "main"})).await;

    // Then main gets a merge of both, with GitHub as committer, as live sync merges such as
    // microsoft/MicroHack 7408bf7 show ("Merge branch 'microsoft:main' into main")
    assert_eq!(synced.status, StatusCode::OK, "{:?}", synced.json());
    assert_eq!(synced.json()["merge_type"], "merge");
    let tip = main_tip(&client, "alice/public").await;
    let commit = client
        .get(&format!(
            "repos/alice/public/commits/{}",
            tip.as_str().unwrap_or_default()
        ))
        .await
        .json();
    let parents: Vec<Value> = commit["parents"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| p["sha"].clone())
        .collect();
    assert_eq!(parents, [ours, theirs]);
    assert_eq!(
        commit["commit"]["message"],
        "Merge branch 'acme:main' into main"
    );
    assert_eq!(commit["commit"]["committer"]["email"], "noreply@github.com");
    for path in ["upstream.txt", "fork.txt"] {
        let read = client
            .get(&format!("repos/alice/public/contents/{path}"))
            .await;
        assert_eq!(read.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn a_conflict_is_409_and_moves_nothing() {
    // Given README.md changed differently on each main
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    for (repo, text) in [
        ("acme/public", "# upstream\n"),
        ("alice/public", "# fork\n"),
    ] {
        let current = client
            .get(&format!("repos/{repo}/contents/README.md"))
            .await
            .json();
        let updated = client
            .call_json(
                Method::PUT,
                &format!("repos/{repo}/contents/README.md"),
                &json!({"message": "edit", "content": STANDARD.encode(text),
                        "sha": current["sha"]}),
            )
            .await;
        assert_eq!(updated.status, StatusCode::OK);
    }
    let before = main_tip(&client, "alice/public").await;

    // When main is synced
    let synced = sync(&client, "alice/public", &json!({"branch": "main"})).await;

    // Then it is 409, as the docs say for a merge conflict, and main does not move
    assert_eq!(synced.status, StatusCode::CONFLICT);
    assert_eq!(main_tip(&client, "alice/public").await, before);
}

#[tokio::test]
async fn a_repository_that_is_not_a_fork_or_a_missing_branch_is_422() {
    // Given acme/public, which is no fork, and alice's fork
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When acme/public is synced, the fork is synced on a missing branch, and with no branch
    let not_fork = sync(&client, "acme/public", &json!({"branch": "main"})).await;
    let missing = sync(&client, "alice/public", &json!({"branch": "nope"})).await;
    let unnamed = sync(&client, "alice/public", &json!({})).await;

    // Then each is 422, as the docs say for a sync that fails for a reason other than a conflict
    assert_eq!(not_fork.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(missing.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(unnamed.status, StatusCode::UNPROCESSABLE_ENTITY);
}
