use std::collections::BTreeMap;

use http::{Method, StatusCode};
use hubdouble_model::node_id::{self, Part};
use hubdouble_model::{Timestamp, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const TOKEN: &str = "ghs_environment_rules_conformance_installation";
const ENVIRONMENTS: &str = "repos/acme/public/environments";
const STAGING: &str = "repos/acme/public/environments/staging";
const POLICIES: &str = "repos/acme/public/environments/staging/deployment-branch-policies";
const RULES: &str = "repos/acme/public/environments/staging/deployment_protection_rules";
const GATE_APP_ID: i64 = 4100;
const GATE_INSTALLATION_ID: i64 = 5100;
const GATE_EVENT: &str = "deployment_protection_rule";

fn gate(offset: i64, events: &[&str]) -> [Value; 2] {
    let slug = format!("gate-{offset}");
    [
        json!({"kind": "app", "id": GATE_APP_ID + offset, "slug": slug, "name": slug,
            "owner": fixture::ORG, "public_key": fixture::APP_PUBLIC_KEY,
            "permissions": {"deployments": "write", "actions": "read", "metadata": "read"},
            "events": events}),
        json!({"kind": "installation", "id": GATE_INSTALLATION_ID + offset, "app": slug,
            "account": fixture::ORG, "repository_selection": "all"}),
    ]
}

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
        if entry["kind"] == "repository" && entry["id"] == fixture::PUBLIC_REPO_ID {
            entry["collaborators"] = json!([{"login": fixture::BOB, "permission": "write"}]);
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

#[tokio::test]
async fn custom_protection_rules_are_enabled_listed_read_and_disabled() {
    // Given two installed Apps that subscribe to the protection rule event, and one that does not
    let apps = [gate(0, &[GATE_EVENT]), gate(1, &[GATE_EVENT]), gate(2, &[])];
    let server = start(apps.into_iter().flatten().collect()).await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    let staging = environment(&client, STAGING, &custom()).await;

    // When the Apps that can protect the environment are listed
    let available = checked(&client.get(&format!("{RULES}/apps")).await, 200);
    let paged = client.get(&format!("{RULES}/apps?per_page=1")).await;

    // Then the list holds the subscribed Apps, each with the URL of its App read
    let member = "available_custom_deployment_protection_rule_integrations";
    assert_eq!(available["total_count"], 2);
    assert_eq!(available[member][0]["id"], GATE_APP_ID);
    assert_eq!(available[member][0]["slug"], "gate-0");
    assert_eq!(available[member][1]["id"], GATE_APP_ID + 1);
    let integration_url = available[member][0]["integration_url"]
        .as_str()
        .unwrap_or_default();
    assert!(integration_url.ends_with("/apps/gate-0"));
    assert_eq!(checked(&paged, 200)["total_count"], 2);
    assert_eq!(paged.json()[member].as_array().map(Vec::len), Some(1));
    assert!(paged.header("link").contains("rel=\"next\""));
    let second = client.get(&format!("{RULES}/apps?per_page=1&page=2")).await;
    assert_eq!(checked(&second, 200)["total_count"], 2);
    assert_eq!(second.json()[member], json!([available[member][1]]));

    // When a rule is enabled for one of them
    let empty = checked(&client.get(RULES).await, 200);
    let body = json!({"integration_id": GATE_APP_ID});
    let created = checked(&client.post(RULES, &body).await, 201);
    let path = format!("{RULES}/{}", created["id"]);
    let read = checked(&client.get(&path).await, 200);
    let listed = checked(&client.get(RULES).await, 200);

    // Then the rule names its App and is enabled
    assert_eq!(
        empty,
        json!({"total_count": 0, "custom_deployment_protection_rules": []})
    );
    assert_eq!(created["enabled"], true);
    assert_eq!(created["app"], available[member][0]);
    assert!(
        created["node_id"]
            .as_str()
            .is_some_and(|n| n.starts_with("GA_"))
    );
    for rule in [&created, &staging["protection_rules"][0]] {
        let node = node_id::decode(rule["node_id"].as_str().unwrap_or_default());
        assert_eq!(
            node.map(|n| n.parts),
            rule["id"].as_i64().map(|id| vec![
                Part::Int(0),
                Part::Int(fixture::PUBLIC_REPO_ID),
                Part::Int(id)
            ])
        );
    }
    assert_eq!(read, created);
    assert_eq!(listed["total_count"], 1);
    assert_eq!(
        listed["custom_deployment_protection_rules"],
        json!([created])
    );

    // And the environment answer does not list it, as live GitHub leaves custom rules out
    let after = checked(&client.get(STAGING).await, 200);
    assert_eq!(after["protection_rules"], staging["protection_rules"]);

    // And a rule of one environment is not found through another
    environment(&client, &format!("{ENVIRONMENTS}/other"), &Value::Null).await;
    let elsewhere = format!(
        "{ENVIRONMENTS}/other/deployment_protection_rules/{}",
        created["id"]
    );
    assert_eq!(client.get(&elsewhere).await.status, StatusCode::NOT_FOUND);
    let absent = format!("{ENVIRONMENTS}/absent/deployment_protection_rules");
    assert_eq!(client.get(&absent).await.status, StatusCode::NOT_FOUND);
    let absent_apps = client.get(&format!("{absent}/apps")).await;
    assert_eq!(absent_apps.status, StatusCode::NOT_FOUND);

    // And the Apps list leaves out the App that protects the environment
    let offered = checked(&client.get(&format!("{RULES}/apps")).await, 200);
    assert_eq!(offered["total_count"], 1);
    assert_eq!(offered[member], json!([available[member][1]]));

    // When the rule is disabled
    let disabled = client.call(Method::DELETE, &path).await;
    let gone = client.get(&path).await;
    let again = client.call(Method::DELETE, &path).await;

    // Then it is gone, the App is offered again, and it can be enabled again
    assert_eq!(disabled.status, StatusCode::NO_CONTENT);
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    assert_eq!(again.status, StatusCode::NOT_FOUND);
    assert_eq!(checked(&client.get(RULES).await, 200)["total_count"], 0);
    let offered = checked(&client.get(&format!("{RULES}/apps")).await, 200);
    assert_eq!(offered, available);
    checked(&client.post(RULES, &body).await, 201);
}

#[tokio::test]
async fn the_rule_list_answers_every_rule_on_each_page() {
    // Given an environment with two enabled rules
    let apps = [gate(0, &[GATE_EVENT]), gate(1, &[GATE_EVENT])];
    let server = start(apps.into_iter().flatten().collect()).await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    environment(&client, STAGING, &Value::Null).await;
    for offset in 0..2 {
        let body = json!({"integration_id": GATE_APP_ID + offset});
        checked(&client.post(RULES, &body).await, 201);
    }

    // When a page past the last is read
    let page = client.get(&format!("{RULES}?per_page=1&page=3")).await;

    // Then it still holds every rule, as live GitHub answers, with the links of that page
    let rules = checked(&page, 200);
    assert_eq!(rules["total_count"], 2);
    assert_eq!(
        rules["custom_deployment_protection_rules"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    assert!(page.header("link").contains("rel=\"prev\""));
}

#[tokio::test]
async fn a_custom_protection_rule_needs_an_app_that_can_protect_the_repository() {
    // Given seven installed Apps that subscribe to the event, one that does not, and one that is not installed
    let mut entries: Vec<Value> = (0..7).flat_map(|n| gate(n, &[GATE_EVENT])).collect();
    entries.extend(gate(7, &["deployment"]));
    let [not_installed, _] = gate(8, &[GATE_EVENT]);
    entries.push(not_installed);
    let server = start(entries).await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    environment(&client, STAGING, &Value::Null).await;
    let enable = |id: i64| {
        let client = client.clone();
        async move { client.post(RULES, &json!({"integration_id": id})).await }
    };

    // When a rule names no App, an App that is not subscribed, one that is not installed or one that does not exist
    let refused = [
        client.post(RULES, &json!({})).await,
        client.post(RULES, &json!({"integration_id": null})).await,
        client
            .post(RULES, &json!({"integration_id": "gate-0"}))
            .await,
        enable(GATE_APP_ID + 7).await,
        enable(GATE_APP_ID + 8).await,
        enable(999_999).await,
    ];

    // Then GitHub answers 422
    for answer in &refused {
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    // And an App is enabled once, and an environment holds at most six rules
    for offset in 0..6 {
        assert_eq!(
            enable(GATE_APP_ID + offset).await.status,
            StatusCode::CREATED
        );
    }
    let twice = enable(GATE_APP_ID).await;
    let seventh = enable(GATE_APP_ID + 6).await;
    assert_eq!(twice.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(seventh.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(checked(&client.get(RULES).await, 200)["total_count"], 6);
}

#[tokio::test]
async fn a_rule_goes_with_the_installation_of_its_app() {
    // Given an environment with the rule of an installed App
    let server = start(gate(0, &[GATE_EVENT]).into()).await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    environment(&client, STAGING, &Value::Null).await;
    let body = json!({"integration_id": GATE_APP_ID});
    let created = checked(&client.post(RULES, &body).await, 201);
    let path = format!("{RULES}/{}", created["id"]);

    // When the App is suspended
    let installation = format!("installation/{GATE_INSTALLATION_ID}");
    let suspended = server
        .admin(
            Method::PATCH,
            &installation,
            Some(&json!({"suspended": true})),
        )
        .await;
    assert_eq!(suspended.status, StatusCode::OK);

    // Then the rule stays, and the App cannot be enabled elsewhere
    assert_eq!(checked(&client.get(RULES).await, 200)["total_count"], 1);
    let apps = checked(&client.get(&format!("{RULES}/apps")).await, 200);
    assert_eq!(apps["total_count"], 0);

    // When the App is uninstalled
    let removed = server.admin(Method::DELETE, &installation, None).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);

    // Then the rule is gone
    assert_eq!(checked(&client.get(RULES).await, 200)["total_count"], 0);
    assert_eq!(client.get(&path).await.status, StatusCode::NOT_FOUND);
    let disabled = client.call(Method::DELETE, &path).await;
    assert_eq!(disabled.status, StatusCode::NOT_FOUND);

    // When the App is installed again
    let [_, mut again] = gate(0, &[GATE_EVENT]);
    if let Some(entry) = again.as_object_mut() {
        entry.remove("kind");
        entry.remove("id");
    }
    let installed = server
        .admin(Method::POST, "installation", Some(&again))
        .await;
    assert!(installed.status.is_success(), "{:?}", installed.body);

    // Then the old rule stays gone, and the App is offered and enabled anew
    assert_eq!(checked(&client.get(RULES).await, 200)["total_count"], 0);
    assert_eq!(client.get(&path).await.status, StatusCode::NOT_FOUND);
    let apps = checked(&client.get(&format!("{RULES}/apps")).await, 200);
    assert_eq!(apps["total_count"], 1);
    let enabled = checked(&client.post(RULES, &body).await, 201);
    assert_ne!(enabled["id"], created["id"]);
    assert_eq!(checked(&client.get(RULES).await, 200)["total_count"], 1);
}

#[tokio::test]
async fn the_apps_that_can_protect_an_environment_are_listed_to_an_administrator_only() {
    // Given an organization owner, and a collaborator who can write to the repository
    let server = start(gate(0, &[GATE_EVENT]).into()).await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    environment(&client, STAGING, &Value::Null).await;
    let owner = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let writer = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);

    // When each lists the Apps
    let listed = owner.get(&format!("{RULES}/apps")).await;
    let refused = writer.get(&format!("{RULES}/apps")).await;

    // Then only the owner gets them, as GitHub asks for admin rights
    assert_eq!(checked(&listed, 200)["total_count"], 1);
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    // And the collaborator still reads the enabled rules
    assert_eq!(checked(&writer.get(RULES).await, 200)["total_count"], 0);
}

#[tokio::test]
async fn an_empty_list_has_no_links_and_the_rule_list_takes_any_page() {
    // Given an environment without patterns and rules, and an installed App
    let server = start(gate(0, &[GATE_EVENT]).into()).await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    environment(&client, STAGING, &custom()).await;

    // When a second page of each empty list is read
    let policies = client.get(&format!("{POLICIES}?per_page=1&page=2")).await;
    let rules = client.get(&format!("{RULES}?per_page=1&page=2")).await;

    // Then live GitHub sends no Link header
    assert_eq!(checked(&policies, 200)["total_count"], 0);
    assert_eq!(checked(&rules, 200)["total_count"], 0);
    assert_eq!(policies.header("link"), "");
    assert_eq!(rules.header("link"), "");

    // When the rule list is asked for a page that every paged list refuses
    let body = json!({"integration_id": GATE_APP_ID});
    checked(&client.post(RULES, &body).await, 201);
    let far = format!("{RULES}?per_page=2&page=9223372036854775807");
    let page = client.get(&far).await;

    // Then it still answers its rules, as live GitHub does
    assert_eq!(checked(&page, 200)["total_count"], 1);
    assert!(page.header("link").contains("rel=\"first\""));
}

#[tokio::test]
async fn a_refused_rule_or_rename_names_the_member_that_is_wrong() {
    // Given an environment with two patterns and one enabled rule
    let server = start(gate(0, &[GATE_EVENT]).into()).await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    environment(&client, STAGING, &custom()).await;
    let main = checked(&client.post(POLICIES, &json!({"name": "main"})).await, 200);
    checked(&client.post(POLICIES, &json!({"name": "next"})).await, 200);
    let body = json!({"integration_id": GATE_APP_ID});
    checked(&client.post(RULES, &body).await, 201);

    // When a pattern takes the name of the other, and the App is enabled again
    let path = format!("{POLICIES}/{}", main["id"]);
    let renamed = client
        .call_json(Method::PUT, &path, &json!({"name": "next"}))
        .await;
    let twice = client.post(RULES, &body).await;

    // Then each 422 has an error for the member, as GitHub's validation errors do
    let renamed = checked(&renamed, 422);
    let twice = checked(&twice, 422);
    assert_eq!(renamed["errors"][0]["field"], "name");
    assert_eq!(twice["errors"][0]["field"], "integration_id");

    // And a rename to the name it has is no conflict
    let same = client
        .call_json(Method::PUT, &path, &json!({"name": "main"}))
        .await;
    assert_eq!(checked(&same, 200)["id"], main["id"]);

    // And a rename reads only the name, as its description has no type
    let with_type = client
        .call_json(Method::PUT, &path, &json!({"name": "trunk", "type": null}))
        .await;
    assert_eq!(checked(&with_type, 200)["type"], "branch");
}

#[tokio::test]
async fn an_id_is_read_as_its_leading_digits() {
    // Given an environment with a pattern and an enabled rule
    let server = start(gate(0, &[GATE_EVENT]).into()).await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    environment(&client, STAGING, &custom()).await;
    let main = checked(&client.post(POLICIES, &json!({"name": "main"})).await, 200);
    let body = json!({"integration_id": GATE_APP_ID});
    let rule = checked(&client.post(RULES, &body).await, 201);

    // When each is read with text after its ID, as live GitHub reads `40249748xyz`
    let policy = client.get(&format!("{POLICIES}/{}xyz", main["id"])).await;
    let padded = client.get(&format!("{POLICIES}/0{}.5", main["id"])).await;
    let gate = client.get(&format!("{RULES}/{}xyz", rule["id"])).await;
    let text_first = client.get(&format!("{RULES}/x{}", rule["id"])).await;
    let id = rule["id"].as_i64().unwrap_or_default();
    let grouped = format!("{RULES}/{}_{}", id / 10, id % 10);
    let underscored = client.get(&grouped).await;
    let with_nul = client
        .call(Method::DELETE, &format!("{RULES}/{id}%00"))
        .await;
    let kept = client.get(&format!("{RULES}/{id}")).await;
    let removed = client.call(Method::DELETE, &format!("{grouped}_")).await;

    // Then the digits before the text name it, and text before the digits names nothing
    assert_eq!(checked(&policy, 200), main);
    assert_eq!(checked(&padded, 200), main);
    assert_eq!(checked(&gate, 200), rule);
    assert_eq!(text_first.status, StatusCode::NOT_FOUND);

    // And an ID with a NUL names nothing, so the rule stays
    assert_eq!(with_nul.status, StatusCode::NOT_FOUND);
    assert_eq!(checked(&kept, 200), rule);

    // And an underscore between digits is skipped, so no shorter ID is read
    assert_eq!(checked(&underscored, 200), rule);
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    assert_eq!(checked(&client.get(RULES).await, 200)["total_count"], 0);
}

#[tokio::test]
async fn an_app_without_the_deployments_permission_cannot_protect_an_environment() {
    // Given an installed App that subscribes to the event and cannot read deployments
    let [mut app, installation] = gate(0, &[GATE_EVENT]);
    app["permissions"] = json!({"actions": "read", "metadata": "read"});
    let server = start(vec![app, installation]).await;
    let client = GoGithub::new(&server).with_token(TOKEN);
    environment(&client, STAGING, &Value::Null).await;

    // When the Apps are listed and a rule is asked for it
    let apps = checked(&client.get(&format!("{RULES}/apps")).await, 200);
    let body = json!({"integration_id": GATE_APP_ID});
    let created = client.post(RULES, &body).await;

    // Then it is not offered and not enabled, as the event needs the deployments permission
    assert_eq!(apps["total_count"], 0);
    assert_eq!(created.status, StatusCode::UNPROCESSABLE_ENTITY);
}
