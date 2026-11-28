use http::{Method, StatusCode};
use hubdouble_testkit::{GoGithub, TestServer, fixture};
use serde_json::{Value, json};

fn fork(id: i64, owner: &str, name: &str, parent: &str, visibility: &str) -> Value {
    json!({"kind": "repository", "id": id, "owner": owner, "name": name,
           "visibility": visibility, "fork_of": parent})
}

async fn start(entries: Vec<Value>) -> TestServer {
    entries
        .into_iter()
        .fold(
            TestServer::builder()
                .frame(hubdouble_api::register_all)
                .fixture(),
            hubdouble_testkit::Builder::entry,
        )
        .start()
        .await
}

async fn set_private(server: &TestServer, full_name: &str, private: bool) {
    let answer = server
        .admin(
            Method::PATCH,
            &format!("repos/{full_name}"),
            Some(&json!({"private": private})),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
}

async fn write_blob(client: &GoGithub, full_name: &str, content: &str) -> String {
    let answer = client
        .post(
            &format!("repos/{full_name}/git/blobs"),
            &json!({"content": content, "encoding": "utf-8"}),
        )
        .await;
    assert_eq!(answer.status, StatusCode::CREATED, "{:?}", answer.body);
    answer.json()["sha"].as_str().unwrap_or_default().to_owned()
}

async fn blob_status(client: &GoGithub, full_name: &str, sha: &str) -> u16 {
    client
        .get(&format!("repos/{full_name}/git/blobs/{sha}"))
        .await
        .status
        .as_u16()
}

async fn lineage(client: &GoGithub, full_name: &str) -> (Value, Value) {
    let answer = client.get(&format!("repos/{full_name}")).await;
    assert_eq!(
        answer.status,
        StatusCode::OK,
        "{full_name}: {:?}",
        answer.body
    );
    let repo = answer.json();
    (repo["fork"].clone(), repo["parent"]["full_name"].clone())
}

#[tokio::test]
async fn a_public_root_made_private_leaves_its_public_forks_in_a_network_of_their_own() {
    // Given acme/public with two public forks, a fork of the older one, a private fork, and a
    // blob written before the change
    let server = start(vec![
        fork(3201, "alice", "older", "acme/public", "public"),
        fork(3202, "bob", "newer", "acme/public", "public"),
        fork(3203, "bob", "deep", "alice/older", "public"),
        fork(3204, "alice", "hidden", "acme/public", "private"),
    ])
    .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let before = write_blob(&alice, "acme/public", "before the split\n").await;

    // When acme/public is made private, and each side writes a blob afterwards
    set_private(&server, "acme/public", true).await;
    let root_after = write_blob(&alice, "acme/public", "root after the split\n").await;
    let fork_after = write_blob(&alice, "alice/older", "fork after the split\n").await;

    // Then the oldest public fork is the new upstream, the other public forks name it, the
    // private fork stays, and only the objects from before the split are on both sides
    assert_eq!(
        lineage(&alice, "alice/older").await,
        (json!(false), Value::Null)
    );
    for name in ["bob/newer", "bob/deep"] {
        assert_eq!(
            lineage(&alice, name).await,
            (json!(true), json!("alice/older")),
            "{name}"
        );
    }
    assert_eq!(
        lineage(&alice, "alice/hidden").await,
        (json!(true), json!("acme/public"))
    );
    for name in ["alice/older", "bob/newer", "bob/deep"] {
        assert_eq!(blob_status(&alice, name, &before).await, 200, "{name}");
        assert_eq!(blob_status(&alice, name, &root_after).await, 404, "{name}");
        assert_eq!(blob_status(&alice, name, &fork_after).await, 200, "{name}");
    }
    for name in ["acme/public", "alice/hidden"] {
        assert_eq!(blob_status(&alice, name, &root_after).await, 200, "{name}");
        assert_eq!(blob_status(&alice, name, &fork_after).await, 404, "{name}");
    }

    // And when the server resets, the forks share the root's network again, and a second
    // split copies what the root holds then
    let reset = server.admin(Method::POST, "reset", None).await;
    assert_eq!(reset.status, StatusCode::NO_CONTENT);
    assert_eq!(
        lineage(&alice, "alice/older").await,
        (json!(true), json!("acme/public"))
    );
    let after_reset = write_blob(&alice, "acme/public", "after the reset\n").await;
    assert_eq!(blob_status(&alice, "alice/older", &after_reset).await, 200);
    set_private(&server, "acme/public", true).await;
    assert_eq!(blob_status(&alice, "alice/older", &after_reset).await, 200);
}

#[tokio::test]
async fn a_private_root_made_public_makes_each_private_fork_standalone() {
    // Given acme/private with a private fork that has a fork of its own, and a blob written
    // before the change
    let server = start(vec![
        fork(3201, "carol", "copy", "acme/private", "private"),
        fork(3202, "carol", "copy-of-copy", "carol/copy", "private"),
    ])
    .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let carol = GoGithub::new(&server).with_token(fixture::CAROL_TOKEN);
    let before = write_blob(&alice, "acme/private", "before the split\n").await;

    // When acme/private is made public, and it writes a blob afterwards
    set_private(&server, "acme/private", false).await;
    let after = write_blob(&alice, "acme/private", "after the split\n").await;

    // Then the private fork stands alone with the objects from before the split, and its own
    // fork stays its fork
    assert_eq!(
        lineage(&carol, "carol/copy").await,
        (json!(false), Value::Null)
    );
    assert_eq!(
        lineage(&carol, "carol/copy-of-copy").await,
        (json!(true), json!("carol/copy"))
    );
    for name in ["carol/copy", "carol/copy-of-copy"] {
        assert_eq!(blob_status(&carol, name, &before).await, 200, "{name}");
        assert_eq!(blob_status(&carol, name, &after).await, 404, "{name}");
    }
}

async fn source(client: &GoGithub, full_name: &str) -> Value {
    client.get(&format!("repos/{full_name}")).await.json()["source"]["full_name"].clone()
}

#[tokio::test]
async fn a_fork_deeper_than_64_keeps_its_objects_and_names_its_real_source() {
    // Given a chain of 65 public forks under acme/public, so the deepest is 64 forks below the
    // direct fork, and a blob written in the deepest
    let chain: Vec<Value> = (1..=65)
        .map(|depth| {
            let parent = if depth == 1 {
                "acme/public".to_owned()
            } else {
                format!("alice/depth-{}", depth - 1)
            };
            fork(
                3300 + depth,
                "alice",
                &format!("depth-{depth}"),
                &parent,
                "public",
            )
        })
        .collect();
    let server = start(chain).await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let deep = write_blob(&alice, "alice/depth-65", "deep in the chain\n").await;
    assert_eq!(source(&alice, "alice/depth-65").await, json!("acme/public"));

    // When acme/public is made private
    set_private(&server, "acme/public", true).await;

    // Then the deepest fork keeps its blob and names the direct fork, now the root, as source
    assert_eq!(blob_status(&alice, "alice/depth-65", &deep).await, 200);
    assert_eq!(
        source(&alice, "alice/depth-65").await,
        json!("alice/depth-1")
    );
}

#[tokio::test]
async fn a_fork_refuses_a_change_of_whether_it_is_private() {
    // Given a public fork of acme/public
    let server = start(vec![fork(3201, "alice", "older", "acme/public", "public")]).await;

    // When the fork is made private
    let answer = server
        .admin(
            Method::PATCH,
            "repos/alice/older",
            Some(&json!({"visibility": "private"})),
        )
        .await;

    // Then it answers a validation error and stays public
    assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    let body = answer.json();
    assert!(body["message"].is_string(), "{body}");
    let error = &body["errors"][0];
    for field in ["resource", "field", "code"] {
        assert!(error[field].is_string(), "{field}: {body}");
    }
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let fork = alice.get("repos/alice/older").await;
    assert_eq!(fork.json()["private"], json!(false));
}
