use http::{Method, StatusCode};
use hubdouble_model::Clock as _;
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
    edit(server, full_name, json!({"private": private})).await;
}

async fn edit(server: &TestServer, full_name: &str, body: Value) {
    let answer = server
        .admin(Method::PATCH, &format!("repos/{full_name}"), Some(&body))
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
}

fn internal_root() -> Value {
    json!({"kind": "repository", "id": 3200, "owner": "acme", "name": "inner",
           "visibility": "internal", "files": {"README.md": "# inner\n"}})
}

async fn visibility(client: &GoGithub, full_name: &str) -> Value {
    client.get(&format!("repos/{full_name}")).await.json()["visibility"].clone()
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
async fn each_repository_of_a_network_counts_every_fork_at_any_depth() {
    // Given acme/public with two forks and a fork of the older one, and a root without forks
    let server = start(vec![
        fork(3201, "alice", "older", "acme/public", "public"),
        fork(3202, "bob", "newer", "acme/public", "public"),
        fork(3203, "bob", "deep", "alice/older", "public"),
        json!({"kind": "repository", "id": 3205, "owner": "bob", "name": "alone",
               "visibility": "public", "files": {"README.md": "# alone\n"}}),
    ])
    .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);

    for (name, expected) in [
        ("acme/public", 3),
        ("alice/older", 3),
        ("bob/newer", 3),
        ("bob/deep", 3),
        ("bob/alone", 0),
    ] {
        // When each repository is read
        let answer = alice.get(&format!("repos/{name}")).await;

        // Then it counts the forks of its whole network, as octocat/Spoon-Knife answered a
        // network_count of 161820 on 2026-12-01, equal to its forks_count
        assert_eq!(answer.status, StatusCode::OK, "{name}");
        assert_eq!(answer.json()["network_count"], json!(expected), "{name}");
    }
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
    // Given acme/private with two private forks, one with a fork of its own, and a blob written
    // before the change
    let server = start(vec![
        fork(3201, "carol", "copy", "acme/private", "private"),
        fork(3202, "carol", "copy-of-copy", "carol/copy", "private"),
        fork(3203, "carol", "other", "acme/private", "private"),
    ])
    .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let carol = GoGithub::new(&server).with_token(fixture::CAROL_TOKEN);
    let before = write_blob(&alice, "acme/private", "before the split\n").await;

    // When acme/private is made public, and it and each direct fork write a blob afterwards
    set_private(&server, "acme/private", false).await;
    let after = write_blob(&alice, "acme/private", "after the split\n").await;
    let copy = write_blob(&carol, "carol/copy", "copy after the split\n").await;
    let other = write_blob(&carol, "carol/other", "other after the split\n").await;

    // Then each private fork stands alone in a network of its own with the objects from
    // before the split, and the fork of one stays its fork
    for name in ["carol/copy", "carol/other"] {
        assert_eq!(
            lineage(&carol, name).await,
            (json!(false), Value::Null),
            "{name}"
        );
    }
    assert_eq!(
        lineage(&carol, "carol/copy-of-copy").await,
        (json!(true), json!("carol/copy"))
    );
    for name in ["carol/copy", "carol/copy-of-copy", "carol/other"] {
        assert_eq!(blob_status(&carol, name, &before).await, 200, "{name}");
        assert_eq!(blob_status(&carol, name, &after).await, 404, "{name}");
    }
    assert_eq!(blob_status(&carol, "carol/copy-of-copy", &copy).await, 200);
    assert_eq!(blob_status(&carol, "carol/other", &copy).await, 404);
    assert_eq!(blob_status(&carol, "carol/copy", &other).await, 404);
}

#[tokio::test]
async fn a_pull_request_from_a_fork_that_leaves_the_network_keeps_its_refs_without_a_head_repo() {
    // Given a public fork bob/public of acme/public with a pull request from its branch
    let server = start(vec![json!({
        "kind": "repository", "id": 3201, "owner": "bob", "name": "public",
        "fork_of": "acme/public",
        "commits": [{"branch": "fork-work", "message": "fork change", "files": {"a.txt": "a\n"}}]
    })])
    .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let created = alice
        .post(
            "repos/acme/public/pulls",
            &json!({"title": "Fork work", "head": "bob:fork-work", "base": "main"}),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let head = created.json()["head"]["sha"].clone();

    // When acme/public is made private, so bob/public leaves its network, and bob pushes to the
    // pull request's head branch
    set_private(&server, "acme/public", true).await;
    let head_sha = head.as_str().unwrap_or_default();
    let tree = bob
        .get(&format!("repos/bob/public/git/commits/{head_sha}"))
        .await
        .json()["tree"]["sha"]
        .clone();
    let commit = bob
        .post(
            "repos/bob/public/git/commits",
            &json!({"message": "after the split", "tree": tree, "parents": [head_sha]}),
        )
        .await;
    assert_eq!(commit.status, StatusCode::CREATED, "{:?}", commit.body);
    let pushed = bob
        .call_json(
            Method::PATCH,
            "repos/bob/public/git/refs/heads/fork-work",
            &json!({"sha": commit.json()["sha"]}),
        )
        .await;

    // Then the push succeeds, and the pull request keeps its head SHA and answers no head
    // repository and no merge, as for a deleted fork
    assert_eq!(pushed.status, StatusCode::OK, "{:?}", pushed.body);
    let pull = alice.get("repos/acme/public/pulls/1").await.json();
    assert_eq!(pull["head"]["sha"], head);
    assert_eq!(pull["head"]["repo"], Value::Null);
    let merge = alice
        .call_json(Method::PUT, "repos/acme/public/pulls/1/merge", &json!({}))
        .await;
    assert_eq!(merge.status, StatusCode::METHOD_NOT_ALLOWED);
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

#[tokio::test]
async fn a_fork_refuses_a_change_between_private_and_internal_and_allows_its_own_visibility() {
    // Given a private fork of acme/private and an internal fork of the internal acme/inner
    let server = start(vec![
        fork(3201, "carol", "copy", "acme/private", "private"),
        internal_root(),
        fork(3202, "acme", "inner-copy", "acme/inner", "internal"),
    ])
    .await;

    for (name, to, from) in [
        ("carol/copy", "internal", "private"),
        ("acme/inner-copy", "private", "internal"),
    ] {
        // When the fork is given the other visibility, then the visibility it has
        let changed = server
            .admin(
                Method::PATCH,
                &format!("repos/{name}"),
                Some(&json!({"visibility": to})),
            )
            .await;
        let kept = server
            .admin(
                Method::PATCH,
                &format!("repos/{name}"),
                Some(&json!({"visibility": from})),
            )
            .await;

        // Then the change answers a validation error, the no-op succeeds, and the fork keeps
        // its visibility
        assert_eq!(changed.status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
        assert_eq!(kept.status, StatusCode::OK, "{name}");
        assert_eq!(kept.json()["visibility"], json!(from), "{name}");
    }
}

#[tokio::test]
async fn a_root_made_internal_keeps_its_forks_and_gives_each_the_visibility_of_its_owner() {
    // Given public forks of acme/public by alice and by acme, with a fork of alice under the
    // acme one, and private forks of acme/private by alice and by acme
    let server = start(vec![
        fork(3201, "alice", "older", "acme/public", "public"),
        fork(3202, "acme", "public-copy", "acme/public", "public"),
        fork(3203, "alice", "deep", "acme/public-copy", "public"),
        fork(3204, "alice", "copy", "acme/private", "private"),
        fork(3205, "acme", "private-copy", "acme/private", "private"),
    ])
    .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);

    // When both roots are made internal, and acme/public writes a blob afterwards
    for root in ["acme/public", "acme/private"] {
        edit(&server, root, json!({"visibility": "internal"})).await;
    }
    let after = write_blob(&alice, "acme/public", "after the change\n").await;

    // Then every fork stays where it was and shares its root's objects, a fork of a user is
    // private and a fork of an organization is internal
    for (name, parent, want) in [
        ("alice/older", "acme/public", "private"),
        ("acme/public-copy", "acme/public", "internal"),
        ("alice/deep", "acme/public-copy", "private"),
        ("alice/copy", "acme/private", "private"),
        ("acme/private-copy", "acme/private", "internal"),
    ] {
        assert_eq!(
            lineage(&alice, name).await,
            (json!(true), json!(parent)),
            "{name}"
        );
        assert_eq!(visibility(&alice, name).await, json!(want), "{name}");
    }
    for name in ["alice/older", "alice/deep"] {
        assert_eq!(blob_status(&alice, name, &after).await, 200, "{name}");
    }
}

#[tokio::test]
async fn a_public_fork_names_only_the_ancestors_its_caller_can_see() {
    // Given the internal acme/inner with a public fork of bob and a public fork of carol under it
    let server = start(vec![
        internal_root(),
        fork(3204, "bob", "open", "acme/inner", "public"),
        fork(3205, "carol", "open", "bob/open", "public"),
    ])
    .await;
    let anonymous = GoGithub::new(&server);
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);

    // When an anonymous caller and alice, an org admin, read carol's and bob's forks
    let hidden = anonymous.get("repos/carol/open").await.json();
    let hidden_parent = anonymous.get("repos/bob/open").await.json();
    let shown = alice.get("repos/carol/open").await.json();

    // Then the anonymous caller sees the public parent but not the internal source or parent,
    // and alice sees both
    assert_eq!(hidden["parent"]["full_name"], json!("bob/open"));
    assert_eq!(hidden.get("source"), None);
    assert_eq!(hidden_parent.get("parent"), None);
    assert_eq!(hidden_parent.get("source"), None);
    assert_eq!(hidden_parent["fork"], json!(true));
    assert_eq!(shown["parent"]["full_name"], json!("bob/open"));
    assert_eq!(shown["source"]["full_name"], json!("acme/inner"));
}

#[tokio::test]
async fn a_fork_leaves_out_an_ancestor_that_its_caller_must_first_authorize_for_sso() {
    // Given the internal acme/inner under SSO, which alice authorized and bob did not, and a
    // public fork of bob and a public fork of carol under it
    let server = start(vec![
        internal_root(),
        fork(3204, "bob", "open", "acme/inner", "public"),
        fork(3205, "carol", "open", "bob/open", "public"),
    ])
    .await;
    enforce_sso_for_alice_only(&server);
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);

    // When bob, an org member, and alice read acme/inner and carol's fork
    let direct = bob.get("repos/acme/inner").await;
    let unauthorized = bob.get("repos/carol/open").await.json();
    let authorized = alice.get("repos/carol/open").await.json();

    // Then bob must authorize SSO to read acme/inner, so carol's fork names it only to alice
    assert_eq!(direct.status, StatusCode::FORBIDDEN);
    assert_eq!(unauthorized["parent"]["full_name"], json!("bob/open"));
    assert_eq!(unauthorized.get("source"), None);
    assert_eq!(authorized["source"]["full_name"], json!("acme/inner"));
}

#[tokio::test]
async fn a_pull_request_from_an_ancestor_under_sso_needs_the_sso_authorization() {
    // Given the internal acme/inner under SSO with a secret branch, which alice authorized and
    // bob did not, and a public fork of bob
    let server = start(secret_network()).await;
    enforce_sso_for_alice_only(&server);
    let pull = json!({"title": "Secret work", "head": "acme:secret", "base": "main"});

    // When bob, an org member, and alice open a pull request on bob/open from acme:secret
    let refused = GoGithub::new(&server)
        .with_token(fixture::BOB_TOKEN)
        .post("repos/bob/open/pulls", &pull)
        .await;
    let created = GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .post("repos/bob/open/pulls", &pull)
        .await;

    // Then bob must authorize SSO first, as a direct read of acme/inner asks
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{:?}", refused.body);
    assert!(refused.header("x-github-sso").starts_with("required; url="));
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
}

#[tokio::test]
async fn a_compare_reads_a_branch_of_another_fork_only_as_a_direct_read_would() {
    // Given the internal acme/inner under SSO with a secret branch, which alice authorized and
    // bob did not, a public fork of bob, and an installation on every acme repository whose
    // token may read metadata only
    let mut seed = secret_network();
    seed.extend([
        json!({"kind": "app", "id": 4010, "slug": "lister", "owner": "acme",
               "public_key": fixture::APP_PUBLIC_KEY, "permissions": {"metadata": "read"}}),
        json!({"kind": "installation", "id": 5010, "app": "lister", "account": "acme",
               "repository_selection": "all", "permissions": {"metadata": "read"}}),
    ]);
    let server = start(seed).await;
    enforce_sso_for_alice_only(&server);
    metadata_installation_token(&server, "ghs_lister_metadata", 4010, 5010);
    let compare = "repos/bob/open/compare/main...acme:secret";

    // When an anonymous caller, bob, the installation and alice compare bob/open with
    // acme:secret
    let anonymous = GoGithub::new(&server).get(compare).await;
    let bob = GoGithub::new(&server)
        .with_token(fixture::BOB_TOKEN)
        .get(compare)
        .await;
    let installation = GoGithub::new(&server)
        .with_token("ghs_lister_metadata")
        .get(compare)
        .await;
    let alice = GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .get(compare)
        .await;

    // Then the anonymous caller gets 404, bob must authorize SSO first, the installation lacks
    // the contents permission on acme/inner, and alice sees the commit
    assert_eq!(
        anonymous.status,
        StatusCode::NOT_FOUND,
        "{:?}",
        anonymous.body
    );
    assert_eq!(bob.status, StatusCode::FORBIDDEN, "{:?}", bob.body);
    assert!(bob.header("x-github-sso").starts_with("required; url="));
    assert_eq!(
        installation.status,
        StatusCode::FORBIDDEN,
        "{:?}",
        installation.body
    );
    assert!(
        installation
            .header("x-accepted-github-permissions")
            .contains("contents=read")
    );
    assert_eq!(alice.status, StatusCode::OK, "{:?}", alice.body);
    assert_eq!(alice.json()["ahead_by"], json!(1));
}

fn metadata_installation_token(server: &TestServer, token: &str, app: i64, installation: i64) {
    app_token(server, token, app, (Some(installation), None));
}

fn app_token(
    server: &TestServer,
    token: &str,
    app: i64,
    (installation, user): (Option<i64>, Option<i64>),
) {
    let now = server.clock.now();
    let kind = if user.is_some() {
        hubdouble_model::TokenKind::User
    } else {
        hubdouble_model::TokenKind::Installation
    };
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<hubdouble_store::Tokens>()
                .insert(hubdouble_model::Token {
                    id,
                    token: token.to_owned(),
                    kind,
                    app_id: Some(app),
                    installation_id: installation,
                    user_id: user,
                    repo_ids: None,
                    permissions: [("metadata".to_owned(), hubdouble_model::Access::Read)].into(),
                    scopes: Vec::new(),
                    expires_at: None,
                    revoked: false,
                    owner_seeded: false,
                    created_at: now,
                })?;
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));
}

#[tokio::test]
async fn a_pull_request_answer_names_its_head_repository_only_to_a_caller_who_can_read_it() {
    // Given a pull request on bob/open from the secret branch of the internal acme/inner under
    // SSO, which alice authorized and bob did not
    let server = start(secret_network()).await;
    enforce_sso_for_alice_only(&server);
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let created = alice
        .post(
            "repos/bob/open/pulls",
            &json!({"title": "Secret work", "head": "acme:secret", "base": "main"}),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let number = created.json()["number"].clone();
    let one = format!("repos/bob/open/pulls/{number}");

    // When an anonymous caller, bob and alice read the pull request, the list and the events of
    // bob/open
    let anonymous = GoGithub::new(&server);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let hidden = anonymous.get(&one).await.json();
    let listed = feed_of(&anonymous, "repos/bob/open/pulls").await;
    let unauthorized = bob.get(&one).await.json();
    let shown = alice.get(&one).await.json();
    let events = "repos/bob/open/events";
    let anonymous_event = opened_event(&feed_of(&anonymous, events).await);
    let bob_event = opened_event(&feed_of(&bob, events).await);
    let alice_event = opened_event(&feed_of(&alice, events).await);

    // Then only alice sees acme/inner as the head repository, and everyone sees the base
    assert_eq!(hidden["head"]["repo"], Value::Null);
    assert_eq!(hidden["head"]["ref"], json!("secret"));
    assert_eq!(hidden["base"]["repo"]["full_name"], json!("bob/open"));
    assert_eq!(listed[0]["head"]["repo"], Value::Null);
    assert_eq!(unauthorized["head"]["repo"], Value::Null);
    assert_eq!(shown["head"]["repo"]["full_name"], json!("acme/inner"));
    assert_eq!(anonymous_event["head"]["repo"], Value::Null);
    assert_eq!(anonymous_event["head"]["ref"], json!("secret"));
    assert_eq!(anonymous_event["base"]["repo"]["id"], json!(3204));
    assert_eq!(bob_event["head"]["repo"], Value::Null);
    assert_eq!(alice_event["head"]["repo"]["id"], json!(3200));
}

#[tokio::test]
async fn a_review_comment_shows_the_checks_of_its_commit_in_the_pull_request_repository() {
    // Given alice's pull request on the public bob/open from the secret branch of the internal
    // acme/inner, a review comment on it, and a failed status of its head in acme/inner
    let server = start(secret_network()).await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let pull = open_secret_pull(&alice).await;
    let review = alice
        .post(
            &format!("{pull}/reviews"),
            &json!({"event": "COMMENT", "body": "Looked", "comments": [
                {"path": "secret.txt", "line": 1, "body": "A note"}]}),
        )
        .await;
    assert_eq!(review.status, StatusCode::OK, "{:?}", review.body);
    let sha = review.json()["commit_id"].clone();
    let status = alice
        .post(
            &format!(
                "repos/acme/inner/statuses/{}",
                sha.as_str().unwrap_or_default()
            ),
            &json!({"state": "failure", "context": "ci"}),
        )
        .await;
    assert_eq!(status.status, StatusCode::CREATED, "{:?}", status.body);

    // When carol, who cannot see acme/inner, reads the comment's commit through GraphQL
    let number: i64 = pull
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .parse()
        .unwrap_or_default();
    let data = hubdouble_testkit::Graphql::new(
        GoGithub::new(&server).with_token(fixture::CAROL_TOKEN),
    )
    .query(
        "query($n: Int!) { repository(owner: \"bob\", name: \"open\") { pullRequest(number: $n) {
            reviewThreads(first: 1) { nodes { comments(first: 1) { nodes {
                originalCommit { oid statusCheckRollup { state } } } } } } } } }",
        &json!({"n": number}),
    )
    .await
    .json();

    // Then the commit is the head, and it has no checks in bob/open
    let commit = &data["data"]["repository"]["pullRequest"]["reviewThreads"]["nodes"][0]["comments"]
        ["nodes"][0]["originalCommit"];
    assert_eq!(commit["oid"], sha, "{data}");
    assert_eq!(commit["statusCheckRollup"], Value::Null, "{data}");
}

async fn reviewed_secret_pull(last_push: bool) -> (TestServer, GoGithub, String) {
    let mut seed = secret_network();
    seed.push(
        json!({"kind": "ruleset", "repository": "bob/open", "name": "stale",
                     "target": "branch", "enforcement": "active",
                     "conditions": {"ref_name": {"include": ["~DEFAULT_BRANCH"], "exclude": []}},
                     "rules": [{"type": "pull_request", "parameters": {
                         "required_approving_review_count": u8::from(last_push),
                         "dismiss_stale_reviews_on_push": true,
                         "require_code_owner_review": false,
                         "require_last_push_approval": last_push,
                         "required_review_thread_resolution": false}}]}),
    );
    let server = start(seed).await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let pull = open_secret_pull(&alice).await;
    for (client, review) in [
        (
            &alice,
            json!({"event": "COMMENT", "body": "Looked", "comments": [
            {"path": "secret.txt", "line": 1, "body": "A note"}]}),
        ),
        (&bob, json!({"event": "APPROVE", "body": "Fine"})),
    ] {
        let answer = client.post(&format!("{pull}/reviews"), &review).await;
        assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    }
    (server, alice, pull)
}

async fn review_state(alice: &GoGithub, pull: &str) -> (Value, Value, [Value; 2], Value) {
    let comments = alice.get(&format!("{pull}/comments")).await.json();
    let reviews = alice.get(&format!("{pull}/reviews")).await.json();
    let pull = alice.get(pull).await.json();
    (
        pull["head"]["sha"].clone(),
        pull["updated_at"].clone(),
        [
            comments[0]["line"].clone(),
            comments[0]["commit_id"].clone(),
        ],
        reviews[1]["state"].clone(),
    )
}

#[tokio::test]
async fn a_push_to_the_head_leaves_a_pull_request_of_an_archived_repository_as_it_was() {
    // Given alice's pull request on bob/open from the secret branch of acme/inner, under a rule
    // of bob/open that dismisses stale approvals on a push, with alice's review comment on line
    // 1 of secret.txt and bob's approval, and then bob/open archived
    let (server, alice, pull) = reviewed_secret_pull(false).await;
    let before = review_state(&alice, &pull).await;
    edit(&server, "bob/open", json!({"archived": true})).await;

    // When a commit that changes line 1 of secret.txt lands on the secret branch, and then
    // another commit on top of it
    push_to_secret(&server, "secret.txt");
    let tip = json!(push_to_secret(&server, "later.txt").to_string());

    // Then the pull request of the read-only bob/open keeps its head commit, its comment's
    // place and bob's approval
    assert_ne!(before.0, tip);
    assert_eq!(before.3, json!("APPROVED"));
    assert_eq!(review_state(&alice, &pull).await, before);
}

#[tokio::test]
async fn unarchiving_a_repository_moves_its_pull_requests_to_their_head_branch() {
    // Given alice's reviewed and approved pull request on the archived bob/open, whose head
    // branch got a commit that changes line 1 of secret.txt while bob/open was archived
    let (server, alice, pull) = reviewed_secret_pull(false).await;
    let reviewed = review_state(&alice, &pull).await.0;
    edit(&server, "bob/open", json!({"archived": true})).await;
    let tip = json!(push_to_secret(&server, "secret.txt").to_string());

    // When bob/open is unarchived
    edit(&server, "bob/open", json!({"archived": false})).await;

    // Then the pull request takes that commit as its head, alice's comment on the changed line
    // is outdated and keeps the head it had before, as GitHub answers an outdated comment, and
    // the rule dismisses bob's approval
    let (head, _, [line, commit], approval) = review_state(&alice, &pull).await;
    assert_eq!(head, tip);
    assert_eq!((line, commit), (Value::Null, reviewed));
    assert_eq!(approval, json!("DISMISSED"));
}

#[tokio::test]
async fn unarchiving_moves_a_pull_request_to_a_head_branch_recreated_while_archived() {
    // Given alice's reviewed and approved pull request on bob/open, whose head branch was
    // deleted, then bob/open archived, and the branch then recreated at a commit that changes
    // line 1 of secret.txt
    let (server, alice, pull) = reviewed_secret_pull(false).await;
    let reviewed = review_state(&alice, &pull).await.0;
    let next = side_commit(&server, "secret.txt");
    set_secret(&server, fixture::ALICE_ID, None);
    edit(&server, "bob/open", json!({"archived": true})).await;
    set_secret(&server, fixture::ALICE_ID, Some(next));

    // When bob/open is unarchived
    edit(&server, "bob/open", json!({"archived": false})).await;

    // Then the pull request takes that commit, alice's comment is outdated and keeps the head it
    // had before, and bob's approval is dismissed
    let next = json!(next.to_string());
    let (head, _, [line, commit], approval) = review_state(&alice, &pull).await;
    assert_eq!(head, next);
    assert_eq!((line, commit), (Value::Null, reviewed));
    assert_eq!(approval, json!("DISMISSED"));
}

#[tokio::test]
async fn a_head_branch_recreated_at_another_commit_dismisses_a_stale_approval() {
    // Given alice's reviewed and approved pull request on bob/open, whose head branch was
    // deleted
    let (server, alice, pull) = reviewed_secret_pull(false).await;
    let reviewed = review_state(&alice, &pull).await.0;
    let next = side_commit(&server, "secret.txt");
    set_secret(&server, fixture::ALICE_ID, None);

    // When the branch is recreated at a commit that changes line 1 of secret.txt
    set_secret(&server, fixture::ALICE_ID, Some(next));

    // Then the pull request takes that commit, alice's comment is outdated and keeps the head it
    // had before, and bob's approval is dismissed at once
    let next = json!(next.to_string());
    let (head, _, [line, commit], approval) = review_state(&alice, &pull).await;
    assert_eq!(head, next);
    assert_eq!((line, commit), (Value::Null, reviewed));
    assert_eq!(approval, json!("DISMISSED"));
}

#[tokio::test]
async fn a_push_while_a_pull_request_is_closed_counts_when_it_reopens() {
    // Given alice's reviewed and approved pull request on bob/open, under a rule that dismisses
    // stale approvals and asks for an approval of the last push by someone else, and bob's
    // commit that changes line 1 of secret.txt while the pull request is closed
    let (server, alice, pull) = reviewed_secret_pull(true).await;
    let reviewed = review_state(&alice, &pull).await.0;
    let closed = alice
        .call_json(Method::PATCH, &pull, &json!({"state": "closed"}))
        .await;
    assert_eq!(closed.status, StatusCode::OK, "{:?}", closed.body);
    let tip = json!(commit_on_inner(&server, fixture::BOB_ID, "secret", "secret.txt").to_string());

    // When alice reopens it and bob approves again
    let reopened = alice
        .call_json(Method::PATCH, &pull, &json!({"state": "open"}))
        .await;
    assert_eq!(reopened.status, StatusCode::OK, "{:?}", reopened.body);
    let (head, _, [line, commit], approval) = review_state(&alice, &pull).await;
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let review = json!({"event": "APPROVE", "body": "Fine"});
    let answer = bob.post(&format!("{pull}/reviews"), &review).await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);

    // Then the pull request takes bob's commit, alice's comment is outdated and keeps the commit it
    // had when it was outdated, bob's first
    // approval is dismissed, and the pull request still needs a review, because bob pushed last
    assert_eq!(head, tip);
    assert_eq!((line, commit), (Value::Null, reviewed));
    assert_eq!(approval, json!("DISMISSED"));
    assert_eq!(review_decision(&alice, &pull).await, "REVIEW_REQUIRED");
}

#[tokio::test]
async fn an_approval_after_an_unarchive_does_not_count_for_the_held_push_of_its_reviewer() {
    // Given alice's pull request on bob/open from the secret branch of acme/inner, under a rule
    // of bob/open that asks for an approval of the last push by someone else, and, while
    // bob/open is archived, bob's commit on the secret branch and then alice's commit that
    // leaves the diff as it is
    let (server, alice, bob, pull) = last_push_pull().await;
    edit(&server, "bob/open", json!({"archived": true})).await;
    commit_on_inner(&server, fixture::BOB_ID, "secret", "later.txt");
    commit_on_inner(&server, fixture::ALICE_ID, "secret", "later.txt");

    // When carol unarchives bob/open and bob approves
    edit(
        &server,
        "bob/open",
        json!({"archived": false, "sender": fixture::CAROL}),
    )
    .await;
    let review = json!({"event": "APPROVE", "body": "Fine"});
    let answer = bob.post(&format!("{pull}/reviews"), &review).await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);

    // Then the pull request still needs a review, because bob pushed last
    assert_eq!(review_decision(&alice, &pull).await, "REVIEW_REQUIRED");
}

#[tokio::test]
async fn a_reset_to_the_head_while_a_pull_request_is_closed_counts_as_the_last_push() {
    // Given alice's pull request on bob/open, under a rule that asks for an approval of the last
    // push by someone else, and, while it is closed, alice's commit on its head branch and then
    // bob's reset of the branch back to the head of the pull request
    let (server, alice, bob, pull) = last_push_pull().await;
    let head = alice.get(&pull).await.json()["head"]["sha"].clone();
    let head = head.as_str().and_then(|sha| sha.parse().ok());
    let closed = alice
        .call_json(Method::PATCH, &pull, &json!({"state": "closed"}))
        .await;
    assert_eq!(closed.status, StatusCode::OK, "{:?}", closed.body);
    commit_on_inner(&server, fixture::ALICE_ID, "secret", "later.txt");
    set_secret(&server, fixture::BOB_ID, head);

    // When alice reopens it and bob approves
    let reopened = alice
        .call_json(Method::PATCH, &pull, &json!({"state": "open"}))
        .await;
    assert_eq!(reopened.status, StatusCode::OK, "{:?}", reopened.body);
    let review = json!({"event": "APPROVE", "body": "Fine"});
    let answer = bob.post(&format!("{pull}/reviews"), &review).await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);

    // Then the pull request still needs a review, because bob's reset changed the diff last
    assert_eq!(review_decision(&alice, &pull).await, "REVIEW_REQUIRED");
}

#[tokio::test]
async fn a_head_branch_restored_at_a_commit_with_the_same_diff_keeps_the_last_pusher() {
    // Given alice's pull request on bob/open, under a rule that asks for an approval of the last
    // push by someone else, with bob's commit on its head branch, and then the branch deleted
    let (server, alice, bob, pull) = last_push_pull().await;
    commit_on_inner(&server, fixture::BOB_ID, "secret", "later.txt");
    let same = side_commit(&server, "later.txt");
    set_secret(&server, fixture::ALICE_ID, None);

    // When alice restores the branch at another commit with the same files, and bob approves
    set_secret(&server, fixture::ALICE_ID, Some(same));
    let review = json!({"event": "APPROVE", "body": "Fine"});
    let answer = bob.post(&format!("{pull}/reviews"), &review).await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);

    // Then the pull request takes that commit and still needs a review, because bob pushed last
    let pulled = alice.get(&pull).await.json();
    assert_eq!(pulled["head"]["sha"], json!(same.to_string()));
    assert_eq!(review_decision(&alice, &pull).await, "REVIEW_REQUIRED");
}

async fn last_push_pull() -> (TestServer, GoGithub, GoGithub, String) {
    let mut seed = secret_network();
    seed.push(
        json!({"kind": "ruleset", "repository": "bob/open", "name": "last push",
                     "target": "branch", "enforcement": "active",
                     "conditions": {"ref_name": {"include": ["~DEFAULT_BRANCH"], "exclude": []}},
                     "rules": [{"type": "pull_request", "parameters": {
                         "required_approving_review_count": 1,
                         "dismiss_stale_reviews_on_push": false,
                         "require_code_owner_review": false, "require_last_push_approval": true,
                         "required_review_thread_resolution": false}}]}),
    );
    let server = start(seed).await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let pull = open_secret_pull(&alice).await;
    (server, alice, bob, pull)
}

async fn review_decision(alice: &GoGithub, pull: &str) -> Value {
    let node = alice.get(pull).await.json()["node_id"].clone();
    let data = hubdouble_testkit::Graphql::new(alice.clone())
        .query(
            "query($id: ID!) {node(id: $id) {... on PullRequest {reviewDecision}}}",
            &json!({"id": node}),
        )
        .await
        .json();
    data["data"]["node"]["reviewDecision"].clone()
}

#[tokio::test]
async fn a_pull_request_from_another_fork_reopens_only_for_a_caller_who_can_read_its_head() {
    // Given a closed pull request on bob/open, where carol may write, from the secret branch of
    // the internal acme/inner under SSO, which alice authorized and bob did not, and a commit
    // on that branch after the close
    let mut seed = secret_network();
    seed[1]["collaborators"] = json!([{"login": "carol", "permission": "write"}]);
    let server = start(seed).await;
    enforce_sso_for_alice_only(&server);
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let one = open_secret_pull(&alice).await;
    let closed = alice
        .call_json(Method::PATCH, &one, &json!({"state": "closed"}))
        .await;
    assert_eq!(closed.status, StatusCode::OK, "{:?}", closed.body);
    let tip = json!(push_to_secret(&server, "later.txt").to_string());
    let reopen = json!({"state": "open"});

    // When bob, carol and then alice reopen it
    let bob = GoGithub::new(&server)
        .with_token(fixture::BOB_TOKEN)
        .call_json(Method::PATCH, &one, &reopen)
        .await;
    let carol = GoGithub::new(&server)
        .with_token(fixture::CAROL_TOKEN)
        .call_json(Method::PATCH, &one, &reopen)
        .await;
    let still = alice.get(&one).await.json();
    let reopened = alice.call_json(Method::PATCH, &one, &reopen).await;

    // Then bob must authorize SSO first, carol, who cannot see acme/inner, is told the head
    // branch is gone, the pull request stays closed on its old head, and alice reopens it on the
    // new commit
    assert_eq!(bob.status, StatusCode::FORBIDDEN, "{:?}", bob.body);
    assert!(bob.header("x-github-sso").starts_with("required; url="));
    assert_eq!(
        carol.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{:?}",
        carol.body
    );
    assert_eq!(still["state"], json!("closed"));
    assert_ne!(still["head"]["sha"], tip);
    assert_eq!(reopened.status, StatusCode::OK, "{:?}", reopened.body);
    assert_eq!(reopened.json()["state"], json!("open"));
    assert_eq!(reopened.json()["head"]["sha"], tip);
}

#[tokio::test]
async fn a_pull_request_from_another_fork_needs_a_contents_read_there_to_open_or_reopen() {
    // Given an App that may write pull requests and read contents on bob's repositories but
    // only read metadata on acme's, alice's user token of that App, and a closed pull request
    // on bob/open from the secret branch of the internal acme/inner with a commit after the
    // close
    let mut seed = secret_network();
    seed.extend([
        json!({"kind": "app", "id": 4011, "slug": "dual", "owner": "acme",
               "public_key": fixture::APP_PUBLIC_KEY,
               "permissions": {"pull_requests": "write", "contents": "read", "metadata": "read"}}),
        json!({"kind": "installation", "id": 5011, "app": "dual", "account": "bob",
               "repository_selection": "all",
               "permissions": {"pull_requests": "write", "contents": "read", "metadata": "read"}}),
        json!({"kind": "installation", "id": 5012, "app": "dual", "account": "acme",
               "repository_selection": "all", "permissions": {"metadata": "read"}}),
    ]);
    let server = start(seed).await;
    enforce_sso_for_alice_only(&server);
    app_token(
        &server,
        "ghu_dual_alice",
        4011,
        (None, Some(fixture::ALICE_ID)),
    );
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let app = GoGithub::new(&server).with_token("ghu_dual_alice");
    let one = open_secret_pull(&alice).await;
    let closed = alice
        .call_json(Method::PATCH, &one, &json!({"state": "closed"}))
        .await;
    assert_eq!(closed.status, StatusCode::OK, "{:?}", closed.body);
    push_to_secret(&server, "later.txt");

    // When alice opens another one and reopens this one through the App
    let opened = app
        .post(
            "repos/bob/open/pulls",
            &json!({"title": "Again", "head": "acme:secret", "base": "main"}),
        )
        .await;
    let reopened = app
        .call_json(Method::PATCH, &one, &json!({"state": "open"}))
        .await;

    // Then both need the contents permission on acme/inner, and the pull request stays closed
    for refused in [&opened, &reopened] {
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{:?}", refused.body);
        assert!(
            refused
                .header("x-accepted-github-permissions")
                .contains("contents=read")
        );
    }
    assert_eq!(alice.get(&one).await.json()["state"], json!("closed"));
}

#[tokio::test]
async fn a_merge_keeps_the_head_branch_of_an_archived_fork() {
    // Given the public acme/tools, which deletes merged head branches, with a feature branch, a
    // public fork bob/tools where alice may write, and alice's pull request there from
    // acme:feature, opened before acme/tools was archived
    let server = start(vec![
        json!({"kind": "repository", "id": 3300, "owner": "acme", "name": "tools",
               "visibility": "public", "delete_branch_on_merge": true,
               "files": {"README.md": "# tools\n"},
               "commits": [{"branch": "feature", "message": "add a tool",
                            "files": {"tool.txt": "t\n"}}]}),
        json!({"kind": "repository", "id": 3301, "owner": "bob", "name": "tools",
               "visibility": "public", "fork_of": "acme/tools",
               "collaborators": [{"login": "alice", "permission": "write"}]}),
    ])
    .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let created = alice
        .post(
            "repos/bob/tools/pulls",
            &json!({"title": "Tool", "head": "acme:feature", "base": "main"}),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    edit(&server, "acme/tools", json!({"archived": true})).await;

    // When alice merges it
    let merged = alice
        .call_json(
            Method::PUT,
            &format!("repos/bob/tools/pulls/{}/merge", created.json()["number"]),
            &json!({}),
        )
        .await;

    // Then the merge succeeds and the archived fork keeps its feature branch
    assert_eq!(merged.status, StatusCode::OK, "{:?}", merged.body);
    let branch = alice.get("repos/acme/tools/branches/feature").await;
    assert_eq!(branch.status, StatusCode::OK, "{:?}", branch.body);
}

#[tokio::test]
async fn a_write_role_on_the_head_repository_edits_a_pull_request_only_after_its_sso() {
    // Given a pull request of alice on bob/open from the secret branch of the internal
    // acme/inner under SSO, where carol, a member of acme, may write and has not authorized SSO
    let mut seed = secret_network();
    seed[0]["collaborators"] = json!([{"login": "carol", "permission": "write"}]);
    seed.push(json!({"kind": "org_membership", "org": "acme", "login": "carol"}));
    let server = start(seed).await;
    enforce_sso_for_alice_only(&server);
    let one = open_secret_pull(&GoGithub::new(&server).with_token(fixture::ALICE_TOKEN)).await;
    let carol = GoGithub::new(&server).with_token(fixture::CAROL_TOKEN);

    // When carol renames it before and after she authorizes SSO for acme
    let before = carol
        .call_json(Method::PATCH, &one, &json!({"title": "Renamed"}))
        .await;
    record_sso(&server, fixture::CAROL_ID);
    let after = carol
        .call_json(Method::PATCH, &one, &json!({"title": "Renamed"}))
        .await;

    // Then her write role on acme/inner counts only after the SSO
    assert_eq!(before.status, StatusCode::FORBIDDEN, "{:?}", before.body);
    assert_eq!(after.status, StatusCode::OK, "{:?}", after.body);
    assert_eq!(after.json()["title"], json!("Renamed"));
}

#[tokio::test]
async fn an_org_admin_bypasses_a_push_rule_of_the_network_root_only_after_its_sso() {
    // Given the internal acme/inner under SSO with a push ruleset that blocks secrets/** for
    // everyone but org admins, and its public fork bob/open, where alice, an acme admin who has
    // not authorized SSO, may write
    let mut seed = secret_network();
    seed[1]["collaborators"] = json!([{"login": "alice", "permission": "write"}]);
    seed.push(
        json!({"kind": "ruleset", "repository": "acme/inner", "name": "no secrets",
                     "target": "push", "enforcement": "active",
                     "bypass_actors": [{"actor_type": "OrganizationAdmin"}],
                     "rules": [{"type": "file_path_restriction",
                                "parameters": {"restricted_file_paths": ["secrets/**"]}}]}),
    );
    let server = start(seed).await;
    enforce_sso(&server);
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let commit = commit_on(&alice, "bob/open", "secrets/key", "k\n").await;
    let main = "repos/bob/open/git/refs/heads/main";

    // When alice moves main of bob/open to a commit that adds secrets/key, before and after she
    // authorizes SSO for acme
    let before = alice
        .call_json(Method::PATCH, main, &json!({"sha": commit}))
        .await;
    record_sso(&server, fixture::ALICE_ID);
    let after = alice
        .call_json(Method::PATCH, main, &json!({"sha": commit}))
        .await;

    // Then the rule of acme/inner holds until her SSO, and then her admin role bypasses it
    assert_eq!(
        before.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{:?}",
        before.body
    );
    assert_eq!(after.status, StatusCode::OK, "{:?}", after.body);
}

#[tokio::test]
async fn a_push_rule_of_a_fork_is_bypassed_only_by_the_role_on_the_network_root() {
    // Given bob's private fork bob/hidden of the internal acme/inner, where bob may only read
    // and alice, an admin of acme/inner, may write, with a push ruleset of the fork that blocks
    // secrets/** for everyone but repository admins
    let mut seed = secret_network();
    let mut hidden = fork(3205, "bob", "hidden", "acme/inner", "private");
    hidden["collaborators"] = json!([{"login": "alice", "permission": "write"}]);
    seed.push(hidden);
    seed.push(
        json!({"kind": "ruleset", "id": 8301, "repository": "bob/hidden", "name": "no secrets",
                     "target": "push", "enforcement": "active",
                     "bypass_actors": [{"actor_type": "RepositoryRole", "actor_id": 5}],
                     "rules": [{"type": "file_path_restriction",
                                "parameters": {"restricted_file_paths": ["secrets/**"]}}]}),
    );
    let server = start(seed).await;
    let main = "repos/bob/hidden/git/refs/heads/main";
    let mut answers = Vec::new();
    for token in [fixture::BOB_TOKEN, fixture::ALICE_TOKEN] {
        let client = GoGithub::new(&server).with_token(token);
        let commit = commit_on(&client, "bob/hidden", "secrets/key", "k\n").await;

        // When bob and then alice read the ruleset and move main of bob/hidden to a commit
        // that adds secrets/key
        let ruleset = client.get("repos/bob/hidden/rulesets/8301").await;
        assert_eq!(ruleset.status, StatusCode::OK, "{:?}", ruleset.body);
        let moved = client
            .call_json(Method::PATCH, main, &json!({"sha": commit}))
            .await;
        answers.push((
            ruleset.json()["current_user_can_bypass"].clone(),
            moved.status,
        ));
    }

    // Then, as GitHub gives a push rule of a fork only the bypass of its root, bob's admin role
    // on the fork does not bypass it and alice's admin role on acme/inner does
    assert_eq!(
        answers,
        [
            (json!("never"), StatusCode::UNPROCESSABLE_ENTITY),
            (json!("always"), StatusCode::OK),
        ]
    );
}

#[tokio::test]
async fn a_fork_names_the_push_rules_of_its_root_only_to_a_caller_who_can_read_the_root() {
    // Given the internal acme/inner under SSO with a push ruleset, which alice authorized and
    // bob did not, and its public fork bob/open
    let mut seed = secret_network();
    seed.push(
        json!({"kind": "ruleset", "id": 8300, "repository": "acme/inner",
                     "name": "no secrets", "target": "push", "enforcement": "active",
                     "rules": [{"type": "file_path_restriction",
                                "parameters": {"restricted_file_paths": ["secrets/**"]}}]}),
    );
    let server = start(seed).await;
    enforce_sso_for_alice_only(&server);
    let rules = "repos/bob/open/rules/branches/main";
    let ruleset = "repos/bob/open/rulesets/8300";
    let callers = [
        GoGithub::new(&server),
        GoGithub::new(&server).with_token(fixture::BOB_TOKEN),
        GoGithub::new(&server).with_token(fixture::ALICE_TOKEN),
    ];

    // When an anonymous caller, bob and alice read the rules of bob/open's main and the ruleset
    let mut answers = Vec::new();
    for caller in &callers {
        answers.push((feed_of(caller, rules).await, caller.get(ruleset).await));
    }

    // Then only alice sees the rule of acme/inner, which governs pushes to bob/open
    for (listed, read) in &answers[..2] {
        assert_eq!(listed, &Vec::<Value>::new());
        assert_eq!(read.status, StatusCode::NOT_FOUND, "{:?}", read.body);
    }
    let (listed, read) = &answers[2];
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["ruleset_source"], json!("acme/inner"));
    assert_eq!(read.status, StatusCode::OK, "{:?}", read.body);
    assert_eq!(read.json()["source"], json!("acme/inner"));
}

async fn commit_on(client: &GoGithub, full_name: &str, path: &str, content: &str) -> String {
    let repo = format!("repos/{full_name}");
    let main = client
        .get(&format!("{repo}/git/ref/heads/main"))
        .await
        .json();
    let parent = main["object"]["sha"].clone();
    let base = client
        .get(&format!(
            "{repo}/git/commits/{}",
            parent.as_str().unwrap_or_default()
        ))
        .await
        .json();
    let tree = client
        .post(
            &format!("{repo}/git/trees"),
            &json!({"base_tree": base["tree"]["sha"],
                    "tree": [{"path": path, "mode": "100644", "type": "blob", "content": content}]}),
        )
        .await
        .json();
    let commit = client
        .post(
            &format!("{repo}/git/commits"),
            &json!({"message": "add a file", "tree": tree["sha"], "parents": [parent]}),
        )
        .await;
    assert_eq!(commit.status, StatusCode::CREATED, "{:?}", commit.body);
    commit.json()["sha"].as_str().unwrap_or_default().to_owned()
}

fn push_to_secret(server: &TestServer, path: &str) -> hubdouble_git::ObjectId {
    commit_on_inner(server, fixture::ALICE_ID, "secret", path)
}

fn side_commit(server: &TestServer, path: &str) -> hubdouble_git::ObjectId {
    let services = server.server.services();
    services
        .store
        .update(|tx| {
            let tip = services.git.resolve_ref(tx, 3200, "refs/heads/secret")?;
            Ok(services.git.update_ref(
                tx,
                3200,
                fixture::ALICE_ID,
                "refs/heads/side",
                None,
                Some(tip),
                false,
            )?)
        })
        .unwrap_or_else(|error| panic!("{error:?}"));
    commit_on_inner(server, fixture::ALICE_ID, "side", path)
}

fn set_secret(server: &TestServer, pusher: i64, to: Option<hubdouble_git::ObjectId>) {
    let services = server.server.services();
    services
        .store
        .update(|tx| {
            let old = services.git.resolve_ref(tx, 3200, "refs/heads/secret").ok();
            Ok(services
                .git
                .update_ref(tx, 3200, pusher, "refs/heads/secret", old, to, true)?)
        })
        .unwrap_or_else(|error| panic!("{error:?}"));
}

fn commit_on_inner(
    server: &TestServer,
    pusher: i64,
    branch: &str,
    path: &str,
) -> hubdouble_git::ObjectId {
    let services = server.server.services();
    let sig = hubdouble_git::Signature::seed();
    services
        .store
        .update(|tx| {
            let parent = services
                .git
                .resolve_ref(tx, 3200, &format!("refs/heads/{branch}"))?;
            Ok(services.git.commit(
                tx,
                3200,
                pusher,
                branch,
                Some(parent),
                &[hubdouble_git::FileChange::Write {
                    path: path.into(),
                    data: std::sync::Arc::from(&b"later\n"[..]),
                    mode: hubdouble_git::EntryMode::File,
                }],
                "later change",
                &sig,
                &sig,
                false,
            )?)
        })
        .unwrap_or_else(|error| panic!("{error:?}"))
}

async fn open_secret_pull(author: &GoGithub) -> String {
    let created = author
        .post(
            "repos/bob/open/pulls",
            &json!({"title": "Secret work", "head": "acme:secret", "base": "main"}),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    format!("repos/bob/open/pulls/{}", created.json()["number"])
}

fn opened_event(feed: &[Value]) -> Value {
    feed.iter()
        .find(|e| e["type"] == "PullRequestEvent")
        .unwrap_or_else(|| panic!("no pull request event in {feed:?}"))["payload"]["pull_request"]
        .clone()
}

async fn feed_of(client: &GoGithub, path: &str) -> Vec<Value> {
    let answer = client.get(path).await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    answer.json().as_array().cloned().unwrap_or_default()
}

fn secret_network() -> Vec<Value> {
    vec![
        json!({"kind": "repository", "id": 3200, "owner": "acme", "name": "inner",
               "visibility": "internal", "files": {"README.md": "# inner\n"},
               "commits": [{"branch": "secret", "message": "secret change",
                            "files": {"secret.txt": "s\n"}}]}),
        fork(3204, "bob", "open", "acme/inner", "public"),
    ]
}

fn enforce_sso_for_alice_only(server: &TestServer) {
    enforce_sso(server);
    record_sso(server, fixture::ALICE_ID);
}

fn enforce_sso(server: &TestServer) {
    server
        .server
        .services()
        .store
        .update(|tx| {
            let accounts = tx.table::<hubdouble_store::Accounts>();
            let mut org = (**accounts
                .get(fixture::ORG_ID)
                .ok_or_else(hubdouble_model::ApiError::not_found)?)
            .clone();
            org.sso_enforced = true;
            tx.table_mut::<hubdouble_store::Accounts>().replace(org)?;
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));
}

fn record_sso(server: &TestServer, user: i64) {
    server
        .server
        .services()
        .store
        .update(|tx| hubdouble_auth::record_sso(tx, user, fixture::ORG_ID))
        .unwrap_or_else(|error| panic!("{error}"));
}

#[tokio::test]
async fn an_internal_root_made_private_removes_the_forks_of_users_without_access() {
    // Given the internal acme/inner with forks of alice, an org admin, of bob, a member without
    // a role on a private repository, and of acme itself, and a public fork of bob with a
    // public fork of carol under it
    let server = start(vec![
        internal_root(),
        fork(3201, "alice", "inner", "acme/inner", "internal"),
        fork(3202, "bob", "inner", "acme/inner", "internal"),
        fork(3203, "acme", "inner-copy", "acme/inner", "internal"),
        fork(3204, "bob", "open", "acme/inner", "public"),
        fork(3205, "carol", "open", "bob/open", "public"),
    ])
    .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);

    // When acme/inner is made private
    edit(&server, "acme/inner", json!({"visibility": "private"})).await;

    // Then bob's fork is gone, and the other forks stay forks of acme/inner and are private
    assert_eq!(
        bob.get("repos/bob/inner").await.status,
        StatusCode::NOT_FOUND
    );
    for name in ["alice/inner", "acme/inner-copy"] {
        assert_eq!(
            lineage(&alice, name).await,
            (json!(true), json!("acme/inner")),
            "{name}"
        );
        assert_eq!(visibility(&alice, name).await, json!("private"), "{name}");
    }

    // And the public fork leaves with its own fork as the upstream of a network of its own,
    // and both stay public
    for (name, lineage_want) in [
        ("bob/open", (json!(false), Value::Null)),
        ("carol/open", (json!(true), json!("bob/open"))),
    ] {
        assert_eq!(lineage(&bob, name).await, lineage_want, "{name}");
        assert_eq!(visibility(&bob, name).await, json!("public"), "{name}");
    }
}

#[tokio::test]
async fn an_internal_root_made_private_keeps_the_forks_under_a_removed_fork() {
    // Given the internal acme/inner, a fork of bob, who has no role on it, and under that fork
    // a fork of alice, an org admin, and a fork of acme
    let server = start(vec![
        internal_root(),
        fork(3201, "bob", "inner", "acme/inner", "internal"),
        fork(3202, "alice", "deeper", "bob/inner", "internal"),
        fork(3203, "acme", "deeper", "bob/inner", "internal"),
    ])
    .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);

    // When acme/inner is made private
    edit(&server, "acme/inner", json!({"visibility": "private"})).await;

    // Then bob's fork is gone, and the forks under it are private forks of acme/inner
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    assert_eq!(
        bob.get("repos/bob/inner").await.status,
        StatusCode::NOT_FOUND
    );
    for name in ["alice/deeper", "acme/deeper"] {
        assert_eq!(
            lineage(&alice, name).await,
            (json!(true), json!("acme/inner")),
            "{name}"
        );
        assert_eq!(visibility(&alice, name).await, json!("private"), "{name}");
    }
}

#[tokio::test]
async fn a_root_made_private_moves_the_public_forks_under_its_non_public_forks() {
    for (root, root_entry, (owner, name), kept_visibility, edit_body) in [
        (
            "acme/public",
            None,
            ("alice", "hidden"),
            "private",
            json!({"private": true}),
        ),
        (
            "acme/inner",
            Some(internal_root()),
            ("acme", "inner-copy"),
            "internal",
            json!({"visibility": "private"}),
        ),
    ] {
        // Given a non-public fork of the root, a public fork of bob under it with a public fork
        // of carol under that, and a public direct fork of alice
        let kept_name = format!("{owner}/{name}");
        let mut entries: Vec<Value> = root_entry.into_iter().collect();
        entries.extend([
            fork(3201, owner, name, root, kept_visibility),
            fork(3202, "bob", "open", &kept_name, "public"),
            fork(3203, "carol", "open", "bob/open", "public"),
            fork(3204, "alice", "newer", root, "public"),
        ]);
        let server = start(entries).await;
        let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
        assert_eq!(
            visibility(&alice, &kept_name).await,
            json!(kept_visibility),
            "{root}"
        );

        // When the root is made private
        edit(&server, root, edit_body).await;

        // Then every public fork joins one public network whose upstream is the oldest, each
        // keeps its own forks, and the non-public fork stays a private fork of the root
        for (name, want) in [
            ("bob/open", (json!(false), Value::Null)),
            ("carol/open", (json!(true), json!("bob/open"))),
            ("alice/newer", (json!(true), json!("bob/open"))),
        ] {
            assert_eq!(lineage(&alice, name).await, want, "{root}: {name}");
            assert_eq!(
                visibility(&alice, name).await,
                json!("public"),
                "{root}: {name}"
            );
        }
        assert_eq!(
            lineage(&alice, &kept_name).await,
            (json!(true), json!(root)),
            "{root}"
        );
        assert_eq!(
            visibility(&alice, &kept_name).await,
            json!("private"),
            "{root}"
        );
    }
}

#[tokio::test]
async fn a_public_fork_in_an_internal_network_takes_the_push_rules_of_the_root() {
    // Given the internal acme/inner with a push ruleset on secrets/**, and a public fork of it
    let server = start(vec![
        internal_root(),
        json!({"kind": "ruleset", "id": 8255, "repository": "acme/inner", "name": "push",
               "target": "push", "enforcement": "active", "bypass_actors": [],
               "rules": [{"type": "file_path_restriction",
                          "parameters": {"restricted_file_paths": ["secrets/**"]}}]}),
        fork(3201, "alice", "open", "acme/inner", "public"),
    ])
    .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);

    // When the fork's branch rules are read, and a branch of the fork is created at a commit
    // that adds a secret
    let rules = alice.get("repos/alice/open/rules/branches/main").await;
    let file = json!({"path": "secrets/key.txt", "mode": "100644", "type": "blob",
                      "content": "key\n"});
    let tree = alice
        .post("repos/alice/open/git/trees", &json!({"tree": [file]}))
        .await
        .json();
    let commit = alice
        .post(
            "repos/alice/open/git/commits",
            &json!({"message": "add a secret", "tree": tree["sha"], "parents": []}),
        )
        .await
        .json();
    let created = alice
        .post(
            "repos/alice/open/git/refs",
            &json!({"ref": "refs/heads/secret", "sha": commit["sha"]}),
        )
        .await;

    // Then the root's push rule is among the fork's rules, and the write is refused
    assert_eq!(rules.status, StatusCode::OK, "{:?}", rules.body);
    let ids: Vec<Value> = rules
        .json()
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| r["ruleset_id"].clone())
        .collect();
    assert_eq!(ids, vec![json!(8255)]);
    assert_eq!(
        created.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{:?}",
        created.body
    );
}

#[tokio::test]
async fn an_internal_root_made_public_detaches_its_non_public_forks() {
    // Given the internal acme/inner with a public, a private and an internal fork
    let server = start(vec![
        internal_root(),
        fork(3201, "alice", "open", "acme/inner", "public"),
        fork(3202, "alice", "hidden", "acme/inner", "private"),
        fork(3203, "acme", "inner-copy", "acme/inner", "internal"),
    ])
    .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);

    // When acme/inner is made public
    edit(&server, "acme/inner", json!({"visibility": "public"})).await;

    // Then the public fork stays, and the others stand alone
    assert_eq!(
        lineage(&alice, "alice/open").await,
        (json!(true), json!("acme/inner"))
    );
    for name in ["alice/hidden", "acme/inner-copy"] {
        assert_eq!(
            lineage(&alice, name).await,
            (json!(false), Value::Null),
            "{name}"
        );
    }
}
