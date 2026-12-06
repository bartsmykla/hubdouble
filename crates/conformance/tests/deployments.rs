use std::collections::BTreeMap;

use http::{Method, StatusCode};
use hubdouble_git::{EntryMode, FileChange, Signature};
use hubdouble_model::{ApiError, Clock as _, Timestamp, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, Delivery, GoGithub, TestServer, fixture, validate};
use serde_json::{Value, json};

const TOKEN: &str = "ghs_deployments_conformance_installation";
const DEPLOYMENTS: &str = "repos/acme/public/deployments";
const ENVIRONMENTS: &str = "repos/acme/public/environments";
const TEAM_ID: i64 = 6001;
const READERS_TEAM_ID: i64 = 6002;
const OTHER_APP_ID: i64 = 4002;
const STATUS_TOKEN: &str = "ghp_deployments_conformance_status_only";

fn entries() -> Vec<Value> {
    let permissions = json!({"deployments": "write", "actions": "read", "administration": "write",
        "statuses": "write", "contents": "write", "metadata": "read"});
    let mut entries = fixture::seed();
    for entry in &mut entries {
        if entry["kind"] == "app" {
            entry["events"] = json!(["deployment", "deployment_status"]);
        }
        if entry["kind"] == "app" || entry["kind"] == "installation" {
            entry["permissions"] = permissions.clone();
        }
    }
    entries.push(
        json!({"kind": "team", "id": TEAM_ID, "org": fixture::ORG, "name": "Deployers",
        "members": [{"login": fixture::BOB}]}),
    );
    entries
}

async fn start(extra: Vec<Value>) -> TestServer {
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for entry in entries().into_iter().chain(extra) {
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

fn app_client(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(TOKEN)
}

fn sha(server: &TestServer, branch: &str) -> String {
    let services = server.server.services();
    services
        .store
        .view(|tx| {
            Ok(services
                .git
                .resolve_ref(tx, fixture::PUBLIC_REPO_ID, &format!("refs/heads/{branch}"))?
                .to_string())
        })
        .unwrap_or_else(|e| panic!("resolve {branch}: {e}"))
}

fn push_to_main(server: &TestServer, path: &str, content: &str) {
    let services = server.server.services();
    services
        .store
        .update(|tx| {
            let git = &services.git;
            let repo = fixture::PUBLIC_REPO_ID;
            let old = git.resolve_ref(tx, repo, "refs/heads/main")?;
            let signature = Signature::seed();
            git.commit(
                tx,
                repo,
                fixture::ALICE_ID,
                "main",
                Some(old),
                &[FileChange::Write {
                    path: path.to_owned(),
                    data: content.as_bytes().into(),
                    mode: EntryMode::File,
                }],
                "Change the default branch",
                &signature,
                &signature,
                false,
            )?;
            Ok::<_, ApiError>(())
        })
        .unwrap_or_else(|e| panic!("push to main: {e}"));
}

fn classic_token(server: &TestServer, token: &str, scopes: &[&str]) {
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: token.to_owned(),
                kind: TokenKind::Personal,
                app_id: None,
                installation_id: None,
                user_id: Some(fixture::ALICE_ID),
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("insert the classic token {token}: {e}"));
}

fn other_app() -> Value {
    json!({"kind": "app", "id": OTHER_APP_ID, "slug": "other-deployer", "name": "Other Deployer",
        "owner": fixture::ORG, "public_key": fixture::APP_PUBLIC_KEY,
        "permissions": {"deployments": "write", "metadata": "read"}, "events": []})
}

fn tag(server: &TestServer, name: &str, branch: &str) {
    let services = server.server.services();
    services
        .store
        .update(|tx| {
            let git = &services.git;
            let repo = fixture::PUBLIC_REPO_ID;
            let at = git.resolve_ref(tx, repo, &format!("refs/heads/{branch}"))?;
            git.update_ref(
                tx,
                repo,
                fixture::ALICE_ID,
                &format!("refs/tags/{name}"),
                None,
                Some(at),
                false,
            )?;
            Ok::<_, ApiError>(())
        })
        .unwrap_or_else(|e| panic!("tag {branch} as {name}: {e}"));
}

fn checked(answer: &Answer, status: u16) -> Value {
    assert_eq!(answer.status.as_u16(), status, "{:?}", answer.body);
    answer.json()
}

async fn deploy(client: &GoGithub, body: &Value) -> Value {
    checked(&client.post(DEPLOYMENTS, body).await, 201)
}

async fn set_status(client: &GoGithub, deployment: &Value, body: &Value) -> Value {
    let path = format!("{DEPLOYMENTS}/{}/statuses", deployment["id"]);
    checked(&client.post(&path, body).await, 201)
}

async fn webhooks(server: &TestServer, event: &str) -> Vec<Value> {
    let all: Vec<Delivery> = server.deliveries_in_queue_order().await;
    all.iter()
        .filter(|d| d.header("x-github-event") == event)
        .map(|d| {
            assert!(d.signed_with(fixture::WEBHOOK_SECRET));
            let payload = d.json();
            validate::webhook_payload(event, Some("created"), &payload)
                .unwrap_or_else(|e| panic!("{event}: {e:?}"));
            payload
        })
        .collect()
}

#[tokio::test]
async fn a_deployment_is_created_listed_read_and_deleted() {
    // Given an installation with the deployments permission, and alice, an owner of the org
    let server = start(vec![]).await;
    let client = app_client(&server);
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let main = sha(&server, "main");

    // When the installation deploys main with GitHub's defaults and alice deploys a tag to staging
    let created = client.post(DEPLOYMENTS, &json!({"ref": "main"})).await;
    let first = checked(&created, 201);
    let second = deploy(
        &alice,
        &json!({"ref": "v1.0.0", "environment": "staging", "task": "deploy:migrations",
            "description": "Ship it", "payload": {"lane": "blue"}, "transient_environment": true}),
    )
    .await;
    let listed = checked(&client.get(DEPLOYMENTS).await, 200);
    let staging = checked(
        &client
            .get(&format!(
                "{DEPLOYMENTS}?environment=staging&task=deploy:migrations&ref=v1.0.0&sha={main}"
            ))
            .await,
        200,
    );
    let other_case = checked(
        &client
            .get(&format!(
                "{DEPLOYMENTS}?environment=STAGING&task=DEPLOY:MIGRATIONS&sha={}%20",
                main.to_uppercase()
            ))
            .await,
        200,
    );
    let other_ref = checked(&client.get(&format!("{DEPLOYMENTS}?ref=V1.0.0")).await, 200);
    let blank = checked(
        &client.get(&format!("{DEPLOYMENTS}?ref=%20&task=%20")).await,
        200,
    );
    let other_task = checked(&client.get(&format!("{DEPLOYMENTS}?task=other")).await, 200);
    let paged = client.get(&format!("{DEPLOYMENTS}?per_page=1")).await;
    let one = format!("{DEPLOYMENTS}/{}", first["id"]);
    let read = checked(&client.get(&one).await, 200);
    let environment = checked(
        &client.get(&format!("{ENVIRONMENTS}/production")).await,
        200,
    );
    let sent = webhooks(&server, "deployment").await;
    let deleted = client.call(Method::DELETE, &one).await;
    let gone = client.get(&one).await;

    // Then the first has the documented defaults and names the App's bot, without an App, as live GitHub answers for a bot
    assert_eq!(created.header("location"), first["url"]);
    assert_eq!(first["sha"], main);
    assert_eq!(first["ref"], "main");
    assert_eq!(first["task"], "deploy");
    assert_eq!(first["environment"], "production");
    assert_eq!(first["original_environment"], "production");
    assert_eq!(first["production_environment"], true);
    assert_eq!(first["transient_environment"], false);
    assert_eq!(first["description"], Value::Null);
    assert_eq!(first["payload"], json!({}));
    assert_eq!(first["creator"]["login"], "fixture-app[bot]");
    assert_eq!(first["performed_via_github_app"], Value::Null);
    assert_eq!(read, first);

    // And the second keeps what alice sent, as a user without an App
    assert_eq!(second["sha"], main);
    assert_eq!(second["ref"], "v1.0.0");
    assert_eq!(second["task"], "deploy:migrations");
    assert_eq!(second["environment"], "staging");
    assert_eq!(second["production_environment"], false);
    assert_eq!(second["transient_environment"], true);
    assert_eq!(second["description"], "Ship it");
    assert_eq!(second["payload"], json!({"lane": "blue"}));
    assert_eq!(second["creator"]["login"], fixture::ALICE);
    assert_eq!(second["performed_via_github_app"], Value::Null);

    // And the list is newest first, filters by each query parameter, without case except for the ref, and pages
    let ids = |list: &Value| -> Vec<Value> {
        list.as_array()
            .into_iter()
            .flatten()
            .map(|d| d["id"].clone())
            .collect()
    };
    assert_eq!(ids(&listed), [second["id"].clone(), first["id"].clone()]);
    assert_eq!(ids(&staging), [second["id"].clone()]);
    assert_eq!(ids(&other_case), [second["id"].clone()]);
    assert_eq!(other_ref, json!([]));
    assert_eq!(ids(&blank), ids(&listed));
    assert_eq!(other_task, json!([]));
    assert_eq!(ids(&checked(&paged, 200)), [second["id"].clone()]);
    assert!(paged.header("link").contains("rel=\"next\""));

    // And the deployment made its environment and sent `deployment` `created` for each
    assert_eq!(environment["name"], "production");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["deployment"]["id"], first["id"]);
    assert_eq!(sent[0]["deployment"]["sha"], main);
    assert_eq!(sent[0]["deployment"]["environment"], "production");
    assert_eq!(sent[0]["workflow"], Value::Null);
    assert_eq!(sent[0]["workflow_run"], Value::Null);
    assert_eq!(sent[0]["sender"]["login"], "fixture-app[bot]");
    assert_eq!(sent[1]["deployment"]["payload"], json!({"lane": "blue"}));

    // And a deleted deployment is gone
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_deployment_needs_a_ref_that_the_repository_has() {
    // Given
    let server = start(vec![]).await;
    let client = app_client(&server);

    // When a deployment names no ref, a ref the repository lacks, a payload that is neither an object nor a string, or an environment name of 256 characters
    let missing = client.post(DEPLOYMENTS, &json!({"task": "deploy"})).await;
    let unknown = client.post(DEPLOYMENTS, &json!({"ref": "no-such"})).await;
    let array_payload = client
        .post(DEPLOYMENTS, &json!({"ref": "main", "payload": [1]}))
        .await;
    let null_payload = client
        .post(DEPLOYMENTS, &json!({"ref": "main", "payload": null}))
        .await;
    let null_flag = client
        .post(DEPLOYMENTS, &json!({"ref": "main", "auto_merge": null}))
        .await;
    let long_name = client
        .post(
            DEPLOYMENTS,
            &json!({"ref": "main", "environment": "e".repeat(256)}),
        )
        .await;
    let listed = checked(&client.get(DEPLOYMENTS).await, 200);

    // Then each is refused and nothing is stored
    assert_eq!(missing.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(array_payload.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(null_payload.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(null_flag.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(long_name.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(listed, json!([]));
}

#[tokio::test]
async fn a_branch_behind_the_default_branch_is_merged_before_it_deploys() {
    // Given the feature branch, which lacks a commit that main got since, and a tag named as the default branch at the older commit
    let server = start(vec![]).await;
    let client = app_client(&server);
    tag(&server, "main", "main");
    push_to_main(&server, "README.md", "# changed\n");
    let behind = sha(&server, "feature");

    // When it is deployed without the merge, with the default merge, and once more
    let unmerged = deploy(&client, &json!({"ref": "feature", "auto_merge": false})).await;
    let merged = client.post(DEPLOYMENTS, &json!({"ref": "feature"})).await;
    let tip = sha(&server, "feature");
    let after = deploy(&client, &json!({"ref": "feature"})).await;
    let commit = checked(
        &client
            .get(&format!("repos/acme/public/commits/{tip}"))
            .await,
        200,
    );

    // Then the first deploys the branch as it was, the second merges main and creates no deployment, and the third deploys the merge
    assert_eq!(unmerged["sha"], behind);
    assert_eq!(merged.status, StatusCode::ACCEPTED);
    assert!(merged.json()["message"].is_string());
    assert_ne!(tip, behind);
    assert_eq!(after["sha"], tip);

    // And the merge commit is the deployer's, with GitHub's message for it, which the answer repeats
    assert_eq!(commit["commit"]["message"], merged.json()["message"]);
    assert_eq!(commit["parents"].as_array().map(Vec::len), Some(2));
    assert_eq!(commit["commit"]["committer"]["name"], "GitHub");
    assert_eq!(
        checked(&client.get(DEPLOYMENTS).await, 200)
            .as_array()
            .map(Vec::len),
        Some(2)
    );
}

#[tokio::test]
async fn a_branch_that_conflicts_with_the_default_branch_is_not_deployed() {
    // Given main and feature, which write different content to one path
    let server = start(vec![]).await;
    let client = app_client(&server);
    push_to_main(&server, "src/feature.txt", "another feature\n");
    let before = sha(&server, "feature");

    // When feature is deployed with the default merge, by its name and by its SHA
    let answer = client.post(DEPLOYMENTS, &json!({"ref": "feature"})).await;
    let by_sha = client.post(DEPLOYMENTS, &json!({"ref": before})).await;

    // Then GitHub answers 409 for both, the branch stays and no deployment exists
    assert_eq!(answer.status, StatusCode::CONFLICT);
    assert_eq!(by_sha.status, StatusCode::CONFLICT);
    assert_eq!(sha(&server, "feature"), before);
    assert_eq!(checked(&client.get(DEPLOYMENTS).await, 200), json!([]));
}

#[tokio::test]
async fn a_failed_commit_status_refuses_a_deployment_unless_the_contexts_are_waived() {
    // Given main with a failed status, a failed check run of the same name, and a passed status
    let status = |state: &str, context: &str| {
        json!({"kind": "status", "repository": "acme/public", "sha": "main",
            "creator": fixture::ALICE, "state": state, "context": context})
    };
    let failed_check = json!({"kind": "check_run", "repository": "acme/public",
        "app": fixture::APP_SLUG, "name": "ci/build", "head_sha": "main",
        "status": "completed", "conclusion": "failure"});
    let server = start(vec![
        status("failure", "ci/build"),
        status("success", "ci/lint"),
        failed_check,
    ])
    .await;
    let client = app_client(&server);

    // When main is deployed with every context, with the passed one, with one never sent, and with none
    let every = client.post(DEPLOYMENTS, &json!({"ref": "main"})).await;
    let passed = client
        .post(
            DEPLOYMENTS,
            &json!({"ref": "main", "required_contexts": ["ci/lint"]}),
        )
        .await;
    let unsent = client
        .post(
            DEPLOYMENTS,
            &json!({"ref": "main", "required_contexts": ["ci/deploy"]}),
        )
        .await;
    let none = client
        .post(
            DEPLOYMENTS,
            &json!({"ref": "main", "required_contexts": []}),
        )
        .await;

    // Then GitHub answers 409 with every context that the commit has, each once, and none for one it never got, and deploys when the required ones passed
    assert_eq!(every.status, StatusCode::CONFLICT);
    let error = &every.json()["errors"][0];
    assert_eq!(error["resource"], "Deployment");
    assert_eq!(error["field"], "required_contexts");
    assert_eq!(
        error["contexts"],
        json!([{"context": "ci/build", "state": "failure"},
               {"context": "ci/lint", "state": "success"}])
    );
    assert_eq!(passed.status, StatusCode::CREATED);
    assert_eq!(unsent.status, StatusCode::CONFLICT);
    assert_eq!(unsent.json()["errors"][0]["contexts"], json!([]));
    assert_eq!(none.status, StatusCode::CREATED);
}

#[tokio::test]
async fn deployment_statuses_are_created_listed_and_read() {
    // Given a deployment to staging
    let server = start(vec![]).await;
    let client = app_client(&server);
    let deployment = deploy(&client, &json!({"ref": "main", "environment": "staging"})).await;
    let other = deploy(&client, &json!({"ref": "main", "environment": "other"})).await;
    let path = format!("{DEPLOYMENTS}/{}", deployment["id"]);
    let statuses = format!("{path}/statuses");

    // When a status reports progress with a log, and a second one reports success in another environment
    let started = client
        .post(
            &statuses,
            &json!({"state": "in_progress", "log_url": "https://ci.example/logs/1",
                "description": "Rolling out"}),
        )
        .await;
    let done = set_status(
        &client,
        &deployment,
        &json!({"state": "success", "environment": "qa",
            "environment_url": "https://qa.example"}),
    )
    .await;
    let kept = set_status(&client, &deployment, &json!({"state": "pending"})).await;
    let listed = checked(&client.get(&statuses).await, 200);
    let paged = client.get(&format!("{statuses}?per_page=1")).await;
    let first = checked(&started, 201);
    let read = checked(
        &client.get(&format!("{statuses}/{}", first["id"])).await,
        200,
    );
    let elsewhere = client
        .get(&format!(
            "{DEPLOYMENTS}/{}/statuses/{}",
            other["id"], first["id"]
        ))
        .await;
    let moved = checked(&client.get(&path).await, 200);
    let environment = client.get(&format!("{ENVIRONMENTS}/qa")).await;
    let sent = webhooks(&server, "deployment_status").await;

    // Then the first status has the log as both URLs and answers its own URL as Location
    assert_eq!(first["state"], "in_progress");
    assert_eq!(first["log_url"], "https://ci.example/logs/1");
    assert_eq!(first["target_url"], "https://ci.example/logs/1");
    assert_eq!(first["description"], "Rolling out");
    assert_eq!(first["environment"], "staging");
    assert_eq!(first["environment_url"], "");
    assert_eq!(first["creator"]["login"], "fixture-app[bot]");
    assert_eq!(first["performed_via_github_app"], Value::Null);
    assert_eq!(first["deployment_url"], deployment["url"]);
    assert_eq!(started.header("location"), first["url"]);
    assert_eq!(read, first);

    // And the second moves the deployment to its environment, which a later status keeps
    assert_eq!(done["environment"], "qa");
    assert_eq!(done["environment_url"], "https://qa.example");
    assert_eq!(done["description"], "");
    assert_eq!(kept["environment"], "qa");
    assert_eq!(moved["environment"], "qa");
    assert_eq!(moved["original_environment"], "staging");
    assert_eq!(environment.status, StatusCode::OK);

    // And the list is newest first and pages, and a status belongs to its deployment only
    let states: Vec<&Value> = listed
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| &s["state"])
        .collect();
    assert_eq!(states, ["pending", "success", "in_progress"]);
    assert!(paged.header("link").contains("rel=\"next\""));
    assert_eq!(elsewhere.status, StatusCode::NOT_FOUND);

    // And each status sent `deployment_status` `created` with the status and its deployment
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0]["deployment_status"]["id"], first["id"]);
    assert_eq!(sent[0]["deployment_status"]["state"], "in_progress");
    assert_eq!(sent[0]["deployment"]["id"], deployment["id"]);
    assert_eq!(sent[1]["deployment_status"]["environment"], "qa");
    assert_eq!(sent[1]["deployment"]["environment"], "qa");
    assert_eq!(sent[1]["sender"]["login"], "fixture-app[bot]");
}

#[tokio::test]
async fn a_deployment_status_needs_a_known_state_and_a_short_description() {
    // Given a deployment
    let server = start(vec![]).await;
    let client = app_client(&server);
    let deployment = deploy(&client, &json!({"ref": "main"})).await;
    let statuses = format!("{DEPLOYMENTS}/{}/statuses", deployment["id"]);

    // When a status has no state, an unknown state, a description of 141 characters or a URL that is none, or names a deployment that does not exist
    let stateless = client.post(&statuses, &json!({"description": "x"})).await;
    let unknown = client.post(&statuses, &json!({"state": "done"})).await;
    let long = client
        .post(
            &statuses,
            &json!({"state": "success", "description": "d".repeat(141)}),
        )
        .await;
    let no_url = client
        .post(
            &statuses,
            &json!({"state": "success", "environment_url": "not a url"}),
        )
        .await;
    let absent = client
        .post(
            &format!("{DEPLOYMENTS}/1/statuses"),
            &json!({"state": "success"}),
        )
        .await;

    // Then each is refused and the deployment has no status
    assert_eq!(stateless.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(long.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(no_url.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(absent.status, StatusCode::NOT_FOUND);
    assert_eq!(checked(&client.get(&statuses).await, 200), json!([]));
}

#[tokio::test]
async fn a_success_replaces_the_earlier_deployment_of_its_environment() {
    // Given two successful deployments to staging, the second with the default auto_inactive, and one to qa that opted out
    let server = start(vec![]).await;
    let client = app_client(&server);
    let staging = json!({"ref": "main", "environment": "staging"});
    let success = json!({"state": "success"});
    let first = deploy(&client, &staging).await;
    set_status(&client, &first, &success).await;
    let second = deploy(&client, &staging).await;
    set_status(&client, &second, &success).await;
    let qa = json!({"ref": "main", "environment": "qa"});
    let kept = deploy(&client, &qa).await;
    set_status(&client, &kept, &success).await;
    let third = deploy(&client, &qa).await;
    set_status(
        &client,
        &third,
        &json!({"state": "success", "auto_inactive": false}),
    )
    .await;

    // When the statuses are read and each staging deployment is deleted, the active one first
    let latest = |deployment: &Value| {
        let path = format!("{DEPLOYMENTS}/{}/statuses", deployment["id"]);
        let client = client.clone();
        async move { checked(&client.get(&path).await, 200)[0]["state"].clone() }
    };
    let (replaced, active, opted_out) = (
        latest(&first).await,
        latest(&second).await,
        latest(&kept).await,
    );
    let sent = webhooks(&server, "deployment_status").await;
    let delete = |deployment: &Value| {
        let path = format!("{DEPLOYMENTS}/{}", deployment["id"]);
        let client = client.clone();
        async move { client.call(Method::DELETE, &path).await }
    };
    let refused = delete(&second).await;
    let inactive = delete(&first).await;
    let alone = delete(&second).await;

    // Then the earlier staging deployment is inactive, without a webhook for that status, and the qa one stays
    assert_eq!(replaced, "inactive");
    assert_eq!(active, "success");
    assert_eq!(opted_out, "success");
    assert_eq!(sent.len(), 4);
    assert!(
        sent.iter()
            .all(|p| p["deployment_status"]["state"] == "success")
    );

    // And GitHub deletes an active deployment only when its environment has no other
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.json()["errors"][0].is_string());
    assert_eq!(inactive.status, StatusCode::NO_CONTENT);
    assert_eq!(alone.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn an_environment_is_created_updated_listed_and_deleted() {
    // Given an installation with the administration permission
    let server = start(vec![]).await;
    let client = app_client(&server);
    let staging = format!("{ENVIRONMENTS}/staging");

    // When environments are created with and without protection
    let created = checked(
        &client
            .call_json(
                Method::PUT,
                &staging,
                &json!({"wait_timer": 30, "prevent_self_review": true,
                    "reviewers": [{"type": "User", "id": fixture::BOB_ID},
                                  {"type": "Team", "id": TEAM_ID}],
                    "deployment_branch_policy": {"protected_branches": false,
                                                 "custom_branch_policies": true}}),
            )
            .await,
        200,
    );
    let plain = checked(
        &client
            .call_json(
                Method::PUT,
                &format!("{ENVIRONMENTS}/Production"),
                &Value::Null,
            )
            .await,
        200,
    );
    let read = checked(&client.get(&format!("{ENVIRONMENTS}/STAGING")).await, 200);
    let listed = checked(&client.get(ENVIRONMENTS).await, 200);
    let paged = client.get(&format!("{ENVIRONMENTS}?per_page=1")).await;

    // Then the answer has one rule for each protection, with its reviewers
    assert_eq!(created["name"], "staging");
    assert_eq!(created["can_admins_bypass"], true);
    let rules = created["protection_rules"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let rule = |kind: &str| {
        rules
            .iter()
            .find(|r| r["type"] == kind)
            .cloned()
            .unwrap_or_else(|| panic!("no {kind} rule in {rules:?}"))
    };
    assert_eq!(rules.len(), 3);
    assert_eq!(rule("wait_timer")["wait_timer"], 30);
    let required = rule("required_reviewers");
    assert_eq!(required["prevent_self_review"], true);
    assert_eq!(required["reviewers"][0]["type"], "User");
    assert_eq!(required["reviewers"][0]["reviewer"]["login"], fixture::BOB);
    assert_eq!(required["reviewers"][1]["type"], "Team");
    assert_eq!(required["reviewers"][1]["reviewer"]["id"], TEAM_ID);
    assert!(rule("branch_policy")["id"].is_i64());
    assert_eq!(
        created["deployment_branch_policy"],
        json!({"protected_branches": false, "custom_branch_policies": true})
    );
    assert_eq!(read, created);

    // And an environment without protection has no rule and no branch policy
    assert_eq!(plain["name"], "Production");
    assert_eq!(plain["protection_rules"], json!([]));
    assert_eq!(plain["deployment_branch_policy"], Value::Null);

    // And the list counts every environment, in name order without case, and pages
    assert_eq!(listed["total_count"], 2);
    assert_eq!(listed["environments"][0]["name"], "Production");
    assert_eq!(listed["environments"][1]["name"], "staging");
    assert_eq!(checked(&paged, 200)["total_count"], 2);
    assert_eq!(
        paged.json()["environments"].as_array().map(Vec::len),
        Some(1)
    );
    assert!(paged.header("link").contains("rel=\"next\""));

    // When the environment is deleted
    let deleted = client.call(Method::DELETE, &staging).await;
    let gone = client.get(&staging).await;
    let again = client.call(Method::DELETE, &staging).await;

    // Then it is gone
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    assert_eq!(again.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_environment_update_keeps_what_the_body_leaves_out() {
    // Given an environment with a wait timer, a reviewer and a branch policy
    let server = start(vec![]).await;
    let client = app_client(&server);
    let staging = format!("{ENVIRONMENTS}/staging");
    let put = |body: Value| {
        let (client, staging) = (client.clone(), staging.clone());
        async move { checked(&client.call_json(Method::PUT, &staging, &body).await, 200) }
    };
    let created = put(json!({"wait_timer": 30,
        "reviewers": [{"type": "User", "id": fixture::BOB_ID}],
        "deployment_branch_policy": {"protected_branches": true,
                                     "custom_branch_policies": false}}))
    .await;

    // When it is updated with one member, with none, and with each protection cleared
    let partial = put(json!({"wait_timer": 45, "can_admins_bypass": false})).await;
    let untouched = put(json!({})).await;
    let cleared =
        put(json!({"wait_timer": 0, "reviewers": null, "deployment_branch_policy": null})).await;

    // Then a member that the body leaves out stays, as go-github v93 clears a timer with 0 and the rest with null
    let rules = |environment: &Value, member: &str| -> Vec<Value> {
        environment["protection_rules"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| r[member].clone())
            .collect()
    };
    assert_eq!(created["can_admins_bypass"], true);
    assert_eq!(rules(&partial, "id"), rules(&created, "id"));
    assert_eq!(rules(&partial, "id").len(), 3);
    assert!(rules(&partial, "wait_timer").contains(&json!(45)));
    assert_eq!(partial["can_admins_bypass"], false);
    assert_eq!(untouched["protection_rules"], partial["protection_rules"]);
    assert_eq!(untouched["can_admins_bypass"], false);

    // And the cleared environment keeps its ID and its bypass setting and has no rule
    assert_eq!(cleared["id"], created["id"]);
    assert_eq!(cleared["can_admins_bypass"], false);
    assert_eq!(cleared["protection_rules"], json!([]));
    assert_eq!(cleared["deployment_branch_policy"], Value::Null);
}

#[tokio::test]
async fn an_environment_refuses_protection_that_github_refuses() {
    // Given
    let server = start(vec![]).await;
    let client = app_client(&server);
    let staging = format!("{ENVIRONMENTS}/staging");
    let reviewers = |count: i64| -> Vec<Value> {
        (0..count)
            .map(|i| json!({"type": "User", "id": fixture::ALICE_ID + i}))
            .collect()
    };

    // When the branch policy sets both kinds alike, the timer passes 30 days, a reviewer is unknown, or seven are listed
    let bodies = [
        json!({"deployment_branch_policy": {"protected_branches": true,
                                            "custom_branch_policies": true}}),
        json!({"deployment_branch_policy": {"protected_branches": false,
                                            "custom_branch_policies": false}}),
        json!({"wait_timer": 43201}),
        json!({"reviewers": [{"type": "User", "id": 999_999}]}),
        json!({"reviewers": [{"type": "Team", "id": fixture::BOB_ID}]}),
        json!({"reviewers": reviewers(7)}),
    ];
    for body in bodies {
        let answer = client.call_json(Method::PUT, &staging, &body).await;

        // Then GitHub answers 422
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    // And no environment was made
    assert_eq!(client.get(&staging).await.status, StatusCode::NOT_FOUND);

    // And a member that GitHub does not describe is refused too
    let misspelled = client
        .call_json(Method::PUT, &staging, &json!({"reviewrs": []}))
        .await;
    assert_eq!(misspelled.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_seeded_deployment_has_its_statuses_and_sends_nothing() {
    // Given a seed with a deployment by alice through the App, and its statuses, one of them through another App
    let server = start(vec![
        other_app(),
        json!({"kind": "deployment", "id": 7001,
            "repository": "acme/public", "ref": "feature", "creator": fixture::ALICE,
            "app": fixture::APP_SLUG, "environment": "preview", "description": "Preview build",
            "statuses": [{"state": "waiting"},
                         {"state": "queued"},
                         {"state": "in_progress", "app": "other-deployer"},
                         {"state": "success", "log_url": "https://ci.example/7001",
                          "environment_url": "https://preview.example"}]}),
    ])
    .await;
    let client = app_client(&server);

    // When it is read
    let deployment = checked(&client.get(&format!("{DEPLOYMENTS}/7001")).await, 200);
    let statuses = checked(
        &client.get(&format!("{DEPLOYMENTS}/7001/statuses")).await,
        200,
    );
    let environment = client.get(&format!("{ENVIRONMENTS}/preview")).await;
    let sent = server.deliveries_in_queue_order().await;

    // Then it has the seeded values, and the seed sent no webhook
    assert_eq!(deployment["sha"], sha(&server, "feature"));
    assert_eq!(deployment["creator"]["login"], fixture::ALICE);
    assert_eq!(
        deployment["performed_via_github_app"]["id"],
        fixture::APP_ID
    );
    assert_eq!(deployment["description"], "Preview build");
    assert_eq!(statuses[0]["log_url"], "https://ci.example/7001");
    assert_eq!(statuses[0]["state"], "success");
    assert_eq!(statuses[0]["environment_url"], "https://preview.example");
    assert_eq!(statuses[1]["state"], "in_progress");
    assert_eq!(statuses[1]["creator"]["login"], fixture::ALICE);
    assert_eq!(statuses[1]["performed_via_github_app"]["id"], OTHER_APP_ID);
    assert_eq!(statuses[2]["state"], "queued");
    assert_eq!(
        statuses[2]["performed_via_github_app"]["id"],
        fixture::APP_ID
    );
    assert_eq!(statuses[3]["state"], "waiting");
    assert_eq!(environment.status, StatusCode::OK);
    assert!(sent.is_empty());
}

#[tokio::test]
async fn a_branch_under_a_ruleset_is_not_merged_for_a_deployment() {
    // Given an active ruleset on the feature branch, which lacks a commit of main
    let server = start(vec![
        json!({"kind": "ruleset", "repository": "acme/public", "name": "guard",
            "target": "branch", "enforcement": "active", "bypass_actors": [],
            "conditions": {"ref_name": {"include": ["refs/heads/feature"], "exclude": []}},
            "rules": [{"type": "pull_request"}]}),
    ])
    .await;
    let client = app_client(&server);
    push_to_main(&server, "README.md", "# changed\n");
    let before = sha(&server, "feature");

    // When the branch is deployed with the default merge, and without it
    let merged = client.post(DEPLOYMENTS, &json!({"ref": "feature"})).await;
    let after = sha(&server, "feature");
    let unmerged = client
        .post(DEPLOYMENTS, &json!({"ref": "feature", "auto_merge": false}))
        .await;

    // Then the merge is refused and the branch stays, and the deployment without a merge is made
    assert_eq!(merged.status, StatusCode::CONFLICT);
    assert_eq!(after, before);
    assert_eq!(checked(&unmerged, 201)["sha"], before);
}

#[tokio::test]
async fn a_classic_token_with_the_deployment_scope_alone_writes_statuses() {
    // Given alice, an owner of the org, with a classic token that holds only repo_deployment, one with only public_repo, and one without scopes
    let server = start(vec![]).await;
    let mut scoped = Token {
        id: 0,
        token: STATUS_TOKEN.to_owned(),
        kind: TokenKind::Personal,
        app_id: None,
        installation_id: None,
        user_id: Some(fixture::ALICE_ID),
        repo_ids: None,
        permissions: BTreeMap::new(),
        scopes: vec!["repo_deployment".to_owned()],
        expires_at: None,
        revoked: false,
        owner_seeded: false,
        created_at: Timestamp::SEED,
    };
    let unscoped = "ghp_deployments_conformance_no_scope";
    let public = "ghp_deployments_conformance_public_repo";
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            scoped.id = tx.next_id();
            tx.table_mut::<Tokens>().insert(scoped.clone())?;
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: unscoped.to_owned(),
                scopes: Vec::new(),
                ..scoped.clone()
            })?;
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: public.to_owned(),
                scopes: vec!["public_repo".to_owned()],
                ..scoped.clone()
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("insert the classic tokens: {e}"));
    let narrow = GoGithub::new(&server).with_token(STATUS_TOKEN);
    let none = GoGithub::new(&server).with_token(unscoped);

    // When each creates a deployment and a status on the public repository
    let deployment = deploy(&narrow, &json!({"ref": "main"})).await;
    let path = format!("{DEPLOYMENTS}/{}/statuses", deployment["id"]);
    let status = narrow.post(&path, &json!({"state": "success"})).await;
    let refused = none.post(&path, &json!({"state": "success"})).await;
    let by_public = GoGithub::new(&server)
        .with_token(public)
        .post(&path, &json!({"state": "pending"}))
        .await;

    // Then the deployment scope or public_repo is enough, and a token without either is refused
    assert_eq!(status.status, StatusCode::CREATED);
    assert_eq!(by_public.status, StatusCode::CREATED);
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_team_reviewer_needs_access_to_a_private_repository() {
    // Given a private repository and its private fork under a user, a team without access and a team that reads both
    let server = start(vec![
        json!({"kind": "repository", "owner": fixture::ALICE, "name": "private-fork",
            "visibility": "private", "fork_of": "acme/private"}),
        json!({"kind": "team", "id": READERS_TEAM_ID, "org": fixture::ORG, "name": "Readers",
            "repositories": [{"repository": fixture::PRIVATE_REPO},
                             {"repository": "alice/private-fork"}]}),
    ])
    .await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let path = "repos/acme/private/environments/staging";
    let reviewer = |team: i64| json!({"reviewers": [{"type": "Team", "id": team}]});

    // When each team is made a reviewer
    let outsider = alice.call_json(Method::PUT, path, &reviewer(TEAM_ID)).await;
    let reader = alice
        .call_json(Method::PUT, path, &reviewer(READERS_TEAM_ID))
        .await;
    let on_fork = alice
        .call_json(
            Method::PUT,
            "repos/alice/private-fork/environments/staging",
            &reviewer(READERS_TEAM_ID),
        )
        .await;

    // Then only the team that reads the repository is accepted, also on the fork outside its organization
    assert_eq!(outsider.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(on_fork.status, StatusCode::OK);
    assert_eq!(
        checked(&reader, 200)["protection_rules"][0]["reviewers"][0]["reviewer"]["id"],
        READERS_TEAM_ID
    );
}

#[tokio::test]
async fn a_team_40_levels_below_a_read_grant_reviews_a_private_repository() {
    // Given far, which reads acme/private, and a chain of 40 teams below it
    let mut extra = vec![json!({"kind": "team", "org": fixture::ORG, "name": "Far",
        "repositories": [{"repository": fixture::PRIVATE_REPO}]})];
    let mut parent = String::from("far");
    for level in 1..=40 {
        let name = format!("level-{level}");
        extra.push(json!({"kind": "team", "org": fixture::ORG, "name": name, "parent": parent}));
        parent = name;
    }
    let server = start(extra).await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let deepest = checked(&alice.get("orgs/acme/teams/level-40").await, 200)["id"].clone();

    // When alice makes the deepest team a reviewer of an environment of acme/private
    let set = alice
        .call_json(
            Method::PUT,
            "repos/acme/private/environments/staging",
            &json!({"reviewers": [{"type": "Team", "id": deepest}]}),
        )
        .await;

    // Then it is taken, as the team inherits far's access however deeply it nests
    assert_eq!(
        checked(&set, 200)["protection_rules"][0]["reviewers"][0]["reviewer"]["id"],
        deepest
    );
}

#[tokio::test]
async fn an_admin_deployment_sends_its_events_and_reserves_its_id() {
    // Given a running server
    let server = start(vec![]).await;
    let client = app_client(&server);
    let entry = |id: i64| {
        json!({"id": id, "repository": "acme/public", "ref": "main",
            "creator": fixture::ALICE, "environment": "staging",
            "statuses": [{"state": "success"}]})
    };

    // When the admin API creates a deployment with an ID above the sequence, and with IDs that are not
    let created = server
        .admin(Method::POST, "deployment", Some(&entry(900_000)))
        .await;
    let zero = server
        .admin(Method::POST, "deployment", Some(&entry(0)))
        .await;
    let taken = server
        .admin(
            Method::POST,
            "deployment",
            Some(&entry(fixture::PUBLIC_REPO_ID)),
        )
        .await;
    let next = deploy(&client, &json!({"ref": "main", "environment": "staging"})).await;
    let all = server.deliveries_in_queue_order().await;

    // Then the first is made, sends both events, and later IDs are above it
    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(zero.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(taken.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(next["id"].as_i64() > Some(900_000));
    let event = |name: &str| {
        all.iter()
            .filter(|d| d.header("x-github-event") == name)
            .map(Delivery::json)
            .find(|p| p["deployment"]["id"] == 900_000)
            .unwrap_or_else(|| panic!("no {name} delivery"))
    };
    assert_eq!(event("deployment")["sender"]["login"], fixture::ALICE);
    assert_eq!(
        event("deployment_status")["deployment_status"]["state"],
        "success"
    );
}

#[tokio::test]
async fn a_branch_named_as_a_full_ref_is_merged_in_place_of_no_other_branch() {
    // Given the branches release and refs/heads/release, both behind main, and a ruleset on release only
    let server = start(vec![
        json!({"kind": "ruleset", "repository": "acme/public", "name": "guard",
            "target": "branch", "enforcement": "active", "bypass_actors": [],
            "conditions": {"ref_name": {"include": ["refs/heads/release"], "exclude": []}},
            "rules": [{"type": "update"}]}),
    ])
    .await;
    let client = app_client(&server);
    let services = server.server.services();
    services
        .store
        .update(|tx| {
            let git = &services.git;
            let repo = fixture::PUBLIC_REPO_ID;
            let at = git.resolve_ref(tx, repo, "refs/heads/main")?;
            for name in ["refs/heads/release", "refs/heads/refs/heads/release"] {
                git.update_ref(tx, repo, fixture::ALICE_ID, name, None, Some(at), false)?;
            }
            Ok::<_, ApiError>(())
        })
        .unwrap_or_else(|e| panic!("create the branches: {e}"));
    push_to_main(&server, "README.md", "# changed\n");
    let before = sha(&server, "release");

    // When the branch with the nested name is deployed by its full ref
    let merged = client
        .post(
            DEPLOYMENTS,
            &json!({"ref": "refs/heads/refs/heads/release"}),
        )
        .await;

    // Then that branch gets the merge, and the branch under the ruleset stays
    assert_eq!(merged.status, StatusCode::ACCEPTED);
    assert_eq!(sha(&server, "release"), before);
    assert_ne!(sha(&server, "refs/heads/release"), before);
}

#[tokio::test]
async fn statuses_older_than_90_days_leave_the_answers_except_the_newest() {
    // Given a deployment with two statuses
    let server = start(vec![]).await;
    let client = app_client(&server);
    let deployment = deploy(&client, &json!({"ref": "main"})).await;
    let queued = set_status(&client, &deployment, &json!({"state": "queued"})).await;
    let success = set_status(&client, &deployment, &json!({"state": "success"})).await;
    let statuses = format!("{DEPLOYMENTS}/{}/statuses", deployment["id"]);
    let one = |status: &Value| format!("{statuses}/{}", status["id"]);

    // When they are read 89 days and 91 days later
    let now = server.clock.now();
    server.clock.set(now.plus_seconds(89 * 86_400));
    let recent = checked(&client.get(&statuses).await, 200);
    server.clock.set(now.plus_seconds(91 * 86_400));
    let aged = checked(&client.get(&statuses).await, 200);
    let old = client.get(&one(&queued)).await;
    let current = client.get(&one(&success)).await;

    // Then GitHub keeps both for 90 days and only the current one after
    assert_eq!(recent.as_array().map(Vec::len), Some(2));
    assert_eq!(aged, json!([success]));
    assert_eq!(old.status, StatusCode::NOT_FOUND);
    assert_eq!(current.status, StatusCode::OK);
}

#[tokio::test]
async fn an_environment_url_holds_the_name_as_it_is() {
    // Given an environment whose name has spaces and a dash outside ASCII
    let server = start(vec![]).await;
    let client = app_client(&server);
    let path = format!("{ENVIRONMENTS}/Preview%20%E2%80%93%20docs");

    // When it is created and read
    let created = checked(&client.call_json(Method::PUT, &path, &json!({})).await, 200);
    let read = checked(&client.get(&path).await, 200);

    // Then GitHub writes the name into `url` as it is and escapes it in `html_url`
    assert_eq!(created["name"], "Preview \u{2013} docs");
    assert!(
        created["url"]
            .as_str()
            .is_some_and(|u| u.ends_with("/environments/Preview \u{2013} docs"))
    );
    assert!(
        created["html_url"]
            .as_str()
            .is_some_and(|u| u.ends_with("environments_filter=Preview+%E2%80%93+docs"))
    );
    assert_eq!(read, created);
}

#[tokio::test]
async fn a_tag_that_shares_its_name_with_a_branch_is_deployed_without_a_merge() {
    // Given a tag named as the feature branch at the same commit, and main ahead of both
    let server = start(vec![]).await;
    let client = app_client(&server);
    tag(&server, "feature", "feature");
    push_to_main(&server, "README.md", "# changed\n");
    let before = sha(&server, "feature");

    // When the name, which resolves to the tag, is deployed with the default merge
    let deployment = deploy(&client, &json!({"ref": "feature"})).await;

    // Then the tag is deployed and the branch stays
    assert_eq!(deployment["sha"], before);
    assert_eq!(sha(&server, "feature"), before);
}

#[tokio::test]
async fn a_text_payload_stays_text_in_the_answer_and_the_webhooks() {
    // Given a deployment whose payload is text that is no JSON object
    let server = start(vec![]).await;
    let client = app_client(&server);

    // When it is created and gets a status
    let deployment = deploy(&client, &json!({"ref": "main", "payload": "hello"})).await;
    set_status(&client, &deployment, &json!({"state": "success"})).await;
    let all = server.deliveries_in_queue_order().await;

    // Then the answer and both deliveries hold the text, as GitHub's description allows
    assert_eq!(deployment["payload"], "hello");
    let payloads: Vec<Value> = all
        .iter()
        .map(|d| d.json()["deployment"]["payload"].clone())
        .collect();
    assert_eq!(payloads, [json!("hello"), json!("hello")]);
}

#[tokio::test]
async fn an_app_without_the_workflows_permission_merges_no_workflow_change() {
    // Given main with a new workflow file that feature lacks, and an installation without the workflows permission
    let server = start(vec![]).await;
    let client = app_client(&server);
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    push_to_main(&server, ".github/workflows/ci.yml", "on: push\n");
    let before = sha(&server, "feature");

    // When the installation deploys feature with the default merge, and then alice does
    let by_app = client.post(DEPLOYMENTS, &json!({"ref": "feature"})).await;
    let kept = sha(&server, "feature");
    let by_user = alice.post(DEPLOYMENTS, &json!({"ref": "feature"})).await;

    // Then the App is refused and the branch stays, and the user's merge is made
    assert_eq!(by_app.status, StatusCode::FORBIDDEN);
    assert_eq!(kept, before);
    assert_eq!(by_user.status, StatusCode::ACCEPTED);
    assert_ne!(sha(&server, "feature"), before);
}

#[tokio::test]
async fn a_classic_token_without_the_workflow_scope_merges_no_workflow_deletion() {
    // Given a workflow file on main and on a topic branch made from it, which main then replaces with a directory of that name, and alice with a classic token without the workflow scope
    let server = start(vec![]).await;
    let services = server.server.services();
    let write = |branch: &'static str, change: FileChange| {
        services
            .store
            .update(|tx| {
                let git = &services.git;
                let repo = fixture::PUBLIC_REPO_ID;
                let old = git.resolve_ref(tx, repo, &format!("refs/heads/{branch}"))?;
                let signature = Signature::seed();
                git.commit(
                    tx,
                    repo,
                    fixture::ALICE_ID,
                    branch,
                    Some(old),
                    &[change],
                    "Change a workflow",
                    &signature,
                    &signature,
                    false,
                )?;
                Ok::<_, ApiError>(())
            })
            .unwrap_or_else(|e| panic!("commit to {branch}: {e}"));
    };
    let workflow = FileChange::Write {
        path: ".github/workflows/ci.yml".to_owned(),
        data: b"on: push\n".as_slice().into(),
        mode: EntryMode::File,
    };
    write("main", workflow);
    services
        .store
        .update(|tx| {
            let git = &services.git;
            let repo = fixture::PUBLIC_REPO_ID;
            let at = git.resolve_ref(tx, repo, "refs/heads/main")?;
            git.update_ref(
                tx,
                repo,
                fixture::ALICE_ID,
                "refs/heads/topic",
                None,
                Some(at),
                false,
            )?;
            Ok::<_, ApiError>(())
        })
        .unwrap_or_else(|e| panic!("create the topic branch: {e}"));
    write(
        "main",
        FileChange::Delete {
            path: ".github/workflows/ci.yml".to_owned(),
        },
    );
    write(
        "main",
        FileChange::Write {
            path: ".github/workflows/ci.yml/nested.yml".to_owned(),
            data: b"on: push\n".as_slice().into(),
            mode: EntryMode::File,
        },
    );
    classic_token(&server, "ghp_deployments_conformance_repo_only", &["repo"]);
    classic_token(
        &server,
        "ghp_deployments_conformance_workflow",
        &["repo_deployment", "workflow"],
    );
    let without = GoGithub::new(&server).with_token("ghp_deployments_conformance_repo_only");
    let with = GoGithub::new(&server).with_token("ghp_deployments_conformance_workflow");
    let before = sha(&server, "topic");

    // When the topic branch is deployed with the default merge by that token, and by one with only the deployment and workflow scopes
    let refused = without.post(DEPLOYMENTS, &json!({"ref": "topic"})).await;
    let kept = sha(&server, "topic");
    let merged = with.post(DEPLOYMENTS, &json!({"ref": "topic"})).await;

    // Then the deletion needs the workflow scope, and the branch moves only with it
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(kept, before);
    assert_eq!(merged.status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn only_a_success_passes_a_context_and_names_match_without_case() {
    // Given the feature commit with a passed status whose name has a letter outside ASCII, and a skipped check run
    let server = start(vec![
        json!({"kind": "status", "repository": "acme/public", "sha": "feature",
            "creator": fixture::ALICE, "state": "success", "context": "CI/Pr\u{e9}paration"}),
        json!({"kind": "check_run", "repository": "acme/public", "app": fixture::APP_SLUG,
            "name": "lint", "head_sha": "feature", "status": "completed",
            "conclusion": "skipped"}),
    ])
    .await;
    let client = app_client(&server);

    // When the commit is deployed with every context, and with the status named in another case
    let every = client.post(DEPLOYMENTS, &json!({"ref": "feature"})).await;
    let named = client
        .post(
            DEPLOYMENTS,
            &json!({"ref": "feature", "required_contexts": ["ci/PR\u{c9}PARATION"]}),
        )
        .await;

    // Then the skipped check run refuses the first, as live GitHub lists `skipped` in such a 409, with the contexts in the order they were made, and the second deploys
    assert_eq!(every.status, StatusCode::CONFLICT);
    assert_eq!(
        every.json()["errors"][0]["contexts"],
        json!([{"context": "lint", "state": "skipped"},
               {"context": "CI/Pr\u{e9}paration", "state": "success"}])
    );
    assert_eq!(named.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_write_refuses_a_body_that_is_no_object() {
    // Given a deployment
    let server = start(vec![]).await;
    let client = app_client(&server);
    let deployment = deploy(&client, &json!({"ref": "main"})).await;
    let statuses = format!("{DEPLOYMENTS}/{}/statuses", deployment["id"]);
    let staging = format!("{ENVIRONMENTS}/staging");

    // When each write gets a JSON array in place of the object, and one a body that is no JSON
    let created = client.post(DEPLOYMENTS, &json!(["main"])).await;
    let status = client
        .post(
            &statuses,
            &json!(["success", null, null, null, null, null, false]),
        )
        .await;
    let environment = client
        .call_json(
            Method::PUT,
            &staging,
            &json!([15, false, null, null, false]),
        )
        .await;
    let malformed = client
        .call_bytes(Method::POST, DEPLOYMENTS, b"[".to_vec())
        .await;

    // Then each is refused and writes nothing, and a body that is no JSON keeps its 400
    assert_eq!(created.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(status.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(environment.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(malformed.status, StatusCode::BAD_REQUEST);
    assert_eq!(checked(&client.get(&statuses).await, 200), json!([]));
    assert_eq!(client.get(&staging).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_replaced_production_deployment_keeps_its_log_in_the_inactive_status() {
    // Given a successful production deployment with a log and an environment URL, and a transient one
    let server = start(vec![]).await;
    let client = app_client(&server);
    let first = deploy(&client, &json!({"ref": "main"})).await;
    let done = json!({"state": "success", "log_url": "https://ci.example/logs/1",
        "description": "Deployed", "environment_url": "https://prod.example"});
    set_status(&client, &first, &done).await;
    let transient = deploy(
        &client,
        &json!({"ref": "main", "transient_environment": true}),
    )
    .await;
    set_status(&client, &transient, &done).await;

    // When a later production deployment succeeds
    let second = deploy(&client, &json!({"ref": "main"})).await;
    set_status(&client, &second, &json!({"state": "success"})).await;
    let newest = |deployment: &Value| {
        let path = format!("{DEPLOYMENTS}/{}/statuses", deployment["id"]);
        let client = client.clone();
        async move { checked(&client.get(&path).await, 200)[0].clone() }
    };
    let (replaced, kept) = (newest(&first).await, newest(&transient).await);

    // Then the earlier one is inactive with its own log and nothing else, as live GitHub answers, and the transient one stays
    assert_eq!(first["production_environment"], true);
    assert_eq!(replaced["state"], "inactive");
    assert_eq!(replaced["log_url"], "https://ci.example/logs/1");
    assert_eq!(replaced["target_url"], "https://ci.example/logs/1");
    assert_eq!(replaced["environment_url"], "");
    assert_eq!(replaced["description"], "");
    assert_eq!(kept["state"], "success");
}
