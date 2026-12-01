use std::collections::BTreeMap;

use http::{Method, StatusCode};
use hubdouble_model::{Timestamp, Token, TokenKind, node_id};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const TOKEN: &str = "ghs_environment_rules_conformance_installation";
const ENVIRONMENTS: &str = "repos/acme/public/environments";
const STAGING: &str = "repos/acme/public/environments/staging";
const POLICIES: &str = "repos/acme/public/environments/staging/deployment-branch-policies";

async fn start(extra: Vec<Value>) -> TestServer {
    let permissions = json!({"actions": "read", "administration": "write", "metadata": "read"});
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for mut entry in fixture::seed().into_iter().chain(extra) {
        let fixture_app = entry["kind"] == "app" && entry["id"] == fixture::APP_ID;
        let fixture_installation =
            entry["kind"] == "installation" && entry["id"] == fixture::INSTALLATION_ID;
        if fixture_app || fixture_installation {
            entry["permissions"] = permissions.clone();
        }
        builder = builder.entry(entry);
    }
    let server = builder.start().await;
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: TOKEN.to_owned(),
                kind: TokenKind::Installation,
                app_id: Some(fixture::APP_ID),
                installation_id: Some(fixture::INSTALLATION_ID),
                user_id: None,
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("insert the installation token: {e}"));
    server
}

fn checked(answer: &Answer, status: u16) -> Value {
    assert_eq!(answer.status.as_u16(), status, "{:?}", answer.body);
    answer.json()
}

async fn environment(client: &GoGithub, path: &str, policy: &Value) -> Value {
    let body = json!({"deployment_branch_policy": policy});
    checked(&client.call_json(Method::PUT, path, &body).await, 200)
}

fn custom() -> Value {
    json!({"protected_branches": false, "custom_branch_policies": true})
}

fn names(list: &Value, member: &str) -> Vec<String> {
    list[member]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["name"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn branch_policies_are_created_listed_read_renamed_and_deleted() {
    // Given an environment that deploys only from selected branches and tags
    let server = start(vec![]).await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    let staging = environment(&client, STAGING, &custom()).await;

    // When a branch pattern without a type, a tag pattern and one more branch pattern are created
    let main = checked(&client.post(POLICIES, &json!({"name": "main"})).await, 200);
    let tags = checked(
        &client
            .post(POLICIES, &json!({"name": "v*", "type": "tag"}))
            .await,
        200,
    );
    let hotfix = checked(
        &client
            .post(POLICIES, &json!({"name": "hotfix/*", "type": "branch"}))
            .await,
        200,
    );
    let listed = checked(&client.get(POLICIES).await, 200);
    let without_case = checked(
        &client
            .get(&format!(
                "{ENVIRONMENTS}/STAGING/deployment-branch-policies"
            ))
            .await,
        200,
    );
    let first_page = client.get(&format!("{POLICIES}?per_page=1")).await;
    let past_the_end = client.get(&format!("{POLICIES}?per_page=1&page=5")).await;
    let read = checked(
        &client.get(&format!("{POLICIES}/{}", tags["id"])).await,
        200,
    );

    // Then a pattern without a type is a branch pattern, and each has GitHub's legacy node ID
    assert_eq!(main["name"], "main");
    assert_eq!(main["type"], "branch");
    assert_eq!(tags["type"], "tag");
    assert_eq!(
        node_id::decode_legacy(main["node_id"].as_str().unwrap_or_default()),
        main["id"]
            .as_i64()
            .map(|id| ("GateBranchPolicy".to_owned(), id))
    );
    assert_eq!(read, tags);

    // And the list counts every pattern, in name order, and pages
    assert_eq!(listed["total_count"], 3);
    assert_eq!(
        names(&listed, "branch_policies"),
        ["hotfix/*", "main", "v*"]
    );
    assert_eq!(without_case, listed);
    assert_eq!(checked(&first_page, 200)["total_count"], 3);
    assert_eq!(names(&first_page.json(), "branch_policies"), ["hotfix/*"]);
    assert!(first_page.header("link").contains("rel=\"next\""));
    assert_eq!(checked(&past_the_end, 200)["total_count"], 3);
    assert_eq!(past_the_end.json()["branch_policies"], json!([]));

    // And the environment keeps its one branch policy rule and its setting
    let after = checked(&client.get(STAGING).await, 200);
    assert_eq!(after["protection_rules"], staging["protection_rules"]);
    assert_eq!(after["deployment_branch_policy"], custom());

    // When a pattern is renamed
    let path = format!("{POLICIES}/{}", hotfix["id"]);
    let renamed = checked(
        &client
            .call_json(Method::PUT, &path, &json!({"name": "release/*/*"}))
            .await,
        200,
    );

    // Then it keeps its ID and type
    assert_eq!(renamed["id"], hotfix["id"]);
    assert_eq!(renamed["name"], "release/*/*");
    assert_eq!(renamed["type"], "branch");
    assert_eq!(checked(&client.get(&path).await, 200), renamed);

    // When it is deleted
    let deleted = client.call(Method::DELETE, &path).await;
    let gone = client.get(&path).await;
    let again = client.call(Method::DELETE, &path).await;

    // Then it is gone
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    assert_eq!(again.status, StatusCode::NOT_FOUND);
    assert_eq!(checked(&client.get(POLICIES).await, 200)["total_count"], 2);
}

#[tokio::test]
async fn a_pattern_that_exists_answers_303_to_the_list() {
    // Given an environment with a branch pattern
    let server = start(vec![]).await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    environment(&client, STAGING, &custom()).await;
    let body = json!({"name": "main", "type": "branch"});
    checked(&client.post(POLICIES, &body).await, 200);

    // When the same pattern is created again, and then as a tag pattern
    let again = client.post(POLICIES, &body).await;
    let as_tag = client
        .post(POLICIES, &json!({"name": "main", "type": "tag"}))
        .await;

    // Then GitHub redirects to the list by repository ID and makes no second pattern
    assert_eq!(again.status, StatusCode::SEE_OTHER);
    assert!(again.header("location").ends_with(&format!(
        "/repositories/{}/environments/staging/deployment-branch-policies",
        fixture::PUBLIC_REPO_ID
    )));
    assert!(again.body.is_empty());

    // And a tag pattern of the same name is another pattern
    assert_eq!(checked(&as_tag, 200)["type"], "tag");
    assert_eq!(checked(&client.get(POLICIES).await, 200)["total_count"], 2);
}

#[tokio::test]
async fn branch_policies_need_an_environment_with_custom_policies() {
    // Given an environment without a branch policy, and one that deploys from protected branches
    let server = start(vec![]).await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    let protected = format!("{ENVIRONMENTS}/protected");
    environment(&client, STAGING, &Value::Null).await;
    environment(
        &client,
        &protected,
        &json!({"protected_branches": true, "custom_branch_policies": false}),
    )
    .await;

    for environment in ["staging", "protected", "absent"] {
        // When its patterns are listed, read or created
        let policies = format!("{ENVIRONMENTS}/{environment}/deployment-branch-policies");
        let listed = client.get(&policies).await;
        let read = client.get(&format!("{policies}/1")).await;
        let created = client.post(&policies, &json!({"name": "main"})).await;

        // Then GitHub answers 404
        assert_eq!(listed.status, StatusCode::NOT_FOUND, "{environment}");
        assert_eq!(read.status, StatusCode::NOT_FOUND, "{environment}");
        assert_eq!(created.status, StatusCode::NOT_FOUND, "{environment}");
    }

    // And a pattern of one environment is not found through another
    let other = format!("{ENVIRONMENTS}/other");
    environment(&client, STAGING, &custom()).await;
    environment(&client, &other, &custom()).await;
    let main = checked(&client.post(POLICIES, &json!({"name": "main"})).await, 200);
    let elsewhere = format!("{other}/deployment-branch-policies/{}", main["id"]);
    assert_eq!(client.get(&elsewhere).await.status, StatusCode::NOT_FOUND);
    let removed = client.call(Method::DELETE, &elsewhere).await;
    assert_eq!(removed.status, StatusCode::NOT_FOUND);
    let not_a_number = client.get(&format!("{POLICIES}/main")).await;
    assert_eq!(not_a_number.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_branch_policy_refuses_a_body_that_the_description_refuses() {
    // Given an environment with two branch patterns
    let server = start(vec![]).await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    environment(&client, STAGING, &custom()).await;
    let main = checked(&client.post(POLICIES, &json!({"name": "main"})).await, 200);
    checked(&client.post(POLICIES, &json!({"name": "next"})).await, 200);
    let path = format!("{POLICIES}/{}", main["id"]);

    // When a pattern has no name, a name that is no text or a type that GitHub does not describe
    let bodies = [
        json!({}),
        json!({"type": "tag"}),
        json!({"name": null}),
        json!({"name": 7}),
        json!({"name": ""}),
        json!({"name": "main", "type": "commit"}),
    ];
    for body in &bodies {
        let created = client.post(POLICIES, body).await;

        // Then GitHub answers 422
        assert_eq!(created.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    for body in &bodies[..5] {
        let renamed = client.call_json(Method::PUT, &path, body).await;
        assert_eq!(renamed.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    // And nothing changed
    let listed = checked(&client.get(POLICIES).await, 200);
    assert_eq!(names(&listed, "branch_policies"), ["main", "next"]);
}

#[tokio::test]
async fn an_environment_without_its_branch_policy_loses_its_patterns() {
    // Given an environment with a branch pattern
    let server = start(vec![]).await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    environment(&client, STAGING, &custom()).await;
    checked(&client.post(POLICIES, &json!({"name": "main"})).await, 200);

    // When the branch policy is removed and set again
    environment(&client, STAGING, &Value::Null).await;
    let hidden = client.get(POLICIES).await;
    environment(&client, STAGING, &custom()).await;
    let listed = checked(&client.get(POLICIES).await, 200);

    // Then the patterns went with the rule that held them
    assert_eq!(hidden.status, StatusCode::NOT_FOUND);
    assert_eq!(listed, json!({"total_count": 0, "branch_policies": []}));

    // And they go with the environment too
    checked(&client.post(POLICIES, &json!({"name": "main"})).await, 200);
    let deleted = client.call(Method::DELETE, STAGING).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    environment(&client, STAGING, &custom()).await;
    assert_eq!(checked(&client.get(POLICIES).await, 200)["total_count"], 0);
}
