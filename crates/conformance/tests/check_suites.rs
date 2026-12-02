use http::{Method, StatusCode};
use hubdouble_api_checks::SuitePreferences;
use hubdouble_git::{EntryMode, FileChange, Signature};
use hubdouble_model::{Access, ApiError, Timestamp, Token, TokenKind};
use hubdouble_store::{Deleted, Repos, Tokens};
use hubdouble_testkit::{Answer, Delivery, GoGithub, TestServer, fixture, validate};
use serde_json::{Value, json};

const TOKEN: &str = "ghs_check_suites_installation";
const NARROW: &str = "ghs_check_suites_without_checks";
const OTHER_TOKEN: &str = "ghs_check_suites_other_app";
const OTHER_APP_ID: i64 = 4002;
const OTHER_INSTALLATION_ID: i64 = 5002;
const PREFERENCES: &str = "repos/acme/public/check-suites/preferences";

fn entries() -> Vec<Value> {
    let mut entries = fixture::seed();
    for entry in &mut entries {
        if entry["kind"] == "app" {
            entry["events"] = json!(["check_run", "check_suite"]);
        }
        if entry["kind"] == "installation" {
            entry["permissions"] = json!({"checks": "write", "contents": "read",
                "metadata": "read"});
        }
    }
    entries.push(
        json!({"kind": "app", "id": OTHER_APP_ID, "slug": "other-checks",
        "name": "Other Checks", "owner": fixture::ORG, "public_key": fixture::APP_PUBLIC_KEY,
        "permissions": {"checks": "write", "metadata": "read"}, "events": ["check_suite"]}),
    );
    entries.push(
        json!({"kind": "installation", "id": OTHER_INSTALLATION_ID, "app": "other-checks",
        "account": fixture::ORG, "repositories": [fixture::PUBLIC_REPO],
        "permissions": {"checks": "write", "metadata": "read"}}),
    );
    entries
}

fn token(
    id: i64,
    value: &str,
    (app, installation): (i64, i64),
    permissions: &[(&str, Access)],
) -> Token {
    Token {
        id,
        token: value.into(),
        kind: TokenKind::Installation,
        app_id: Some(app),
        installation_id: Some(installation),
        user_id: None,
        repo_ids: None,
        permissions: permissions
            .iter()
            .map(|(p, a)| ((*p).to_owned(), *a))
            .collect(),
        scopes: vec![],
        expires_at: None,
        revoked: false,
        owner_seeded: false,
        created_at: Timestamp::SEED,
    }
}

async fn start() -> TestServer {
    let mut builder = TestServer::builder().register(hubdouble_api_checks::register);
    for entry in entries() {
        builder = builder.entry(entry);
    }
    let server = builder.start().await;
    let fixture_app = (fixture::APP_ID, fixture::INSTALLATION_ID);
    let other_app = (OTHER_APP_ID, OTHER_INSTALLATION_ID);
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            for (value, app, permissions) in [
                (TOKEN, fixture_app, &[][..]),
                (NARROW, fixture_app, &[("metadata", Access::Read)][..]),
                (OTHER_TOKEN, other_app, &[][..]),
            ] {
                let id = tx.next_id();
                tx.table_mut::<Tokens>()
                    .insert(token(id, value, app, permissions))?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("insert the check suite tokens: {e}"));
    server
}

fn app_client(server: &TestServer) -> GoGithub {
    GoGithub::enterprise(server).with_token(TOKEN)
}

fn push_feature(server: &TestServer) -> String {
    let services = server.server.services();
    services
        .store
        .update(|tx| {
            let git = &services.git;
            let repo = fixture::PUBLIC_REPO_ID;
            let old = git.resolve_ref(tx, repo, "refs/heads/feature")?;
            let signature = Signature::seed();
            let new = git.commit(
                tx,
                repo,
                fixture::ALICE_ID,
                "feature",
                Some(old),
                &[FileChange::Write {
                    path: "src/feature.txt".to_owned(),
                    data: b"changed\n".as_slice().into(),
                    mode: EntryMode::File,
                }],
                "Change the feature",
                &signature,
                &signature,
                false,
            )?;
            Ok::<_, ApiError>(new.to_string())
        })
        .unwrap_or_else(|e| panic!("push the feature branch: {e}"))
}

fn checked(answer: &Answer, status: u16, operation: &str) -> Value {
    assert_eq!(
        answer.status.as_u16(),
        status,
        "{operation}: {:?}",
        answer.json()
    );
    answer.json()
}

async fn drain(server: &TestServer) -> Vec<Delivery> {
    let drained = server.admin(Method::POST, "hooks/drain", None).await;
    assert!(drained.status.is_success());
    server.receiver.received().await
}

fn suites_requested(all: &[Delivery]) -> Vec<Value> {
    all.iter()
        .filter(|d| d.header("x-github-event") == "check_suite")
        .map(|d| {
            assert!(d.signed_with(fixture::WEBHOOK_SECRET));
            d.json()
        })
        .filter(|p| p["action"] == "requested")
        .inspect(|p| {
            validate::webhook_payload("check_suite", Some("requested"), p)
                .unwrap_or_else(|e| panic!("check_suite.requested: {e:?}"));
        })
        .collect()
}

#[tokio::test]
async fn preferences_turn_off_the_suites_a_push_makes_for_an_app() {
    // Given the other App turns its automatic suites off, and the fixture App keeps them on
    let server = start().await;
    let client = app_client(&server);
    let off = json!({"auto_trigger_checks": [{"app_id": OTHER_APP_ID, "setting": false}]});
    let first = checked(
        &client.call_json(Method::PATCH, PREFERENCES, &off).await,
        200,
        "checks/set-suites-preferences",
    );
    let on = json!({"auto_trigger_checks": [{"app_id": fixture::APP_ID, "setting": true}]});
    let merged = checked(
        &client.call_json(Method::PATCH, PREFERENCES, &on).await,
        200,
        "checks/set-suites-preferences",
    );
    drain(&server).await;
    // When the feature branch is pushed
    let head = push_feature(&server);
    let all = drain(&server).await;
    let listed = checked(
        &client
            .get(&format!("repos/acme/public/commits/{head}/check-suites"))
            .await,
        200,
        "checks/list-suites-for-ref",
    );
    // Then each call answers every setting by App ID, and only the fixture App gets a suite
    assert_eq!(
        first["preferences"]["auto_trigger_checks"],
        json!([{"app_id": OTHER_APP_ID, "setting": false}])
    );
    assert_eq!(
        merged["preferences"]["auto_trigger_checks"],
        json!([{"app_id": fixture::APP_ID, "setting": true},
               {"app_id": OTHER_APP_ID, "setting": false}])
    );
    assert_eq!(merged["repository"]["full_name"], "acme/public");
    let requested = suites_requested(&all);
    assert_eq!(requested.len(), 1);
    assert_eq!(requested[0]["installation"]["id"], fixture::INSTALLATION_ID);
    assert_eq!(listed["total_count"], 1);
    assert_eq!(listed["check_suites"][0]["app"]["id"], fixture::APP_ID);
}

#[tokio::test]
async fn a_person_needs_admin_rights_to_set_preferences() {
    // Given bob, a member of acme without admin rights on acme/public, and alice, its admin
    let server = start().await;
    let body = json!({"auto_trigger_checks": [{"app_id": fixture::APP_ID, "setting": false}]});
    let set = |token: &'static str| {
        let client = GoGithub::enterprise(&server).with_token(token);
        let body = body.clone();
        async move { client.call_json(Method::PATCH, PREFERENCES, &body).await }
    };
    // When
    let bob = set(fixture::BOB_TOKEN).await;
    let alice = set(fixture::ALICE_TOKEN).await;
    // Then
    assert_eq!(bob.status, StatusCode::FORBIDDEN);
    assert_eq!(alice.status, StatusCode::OK);
}

#[tokio::test]
async fn every_suite_operation_hides_unseen_repositories_and_needs_its_permission() {
    // Given
    let server = start().await;
    let head = push_feature(&server);
    let operations = [
        (Method::PATCH, "check-suites/preferences".to_owned()),
    ];
    let installed = app_client(&server);
    let narrow = GoGithub::enterprise(&server).with_token(NARROW);
    let body = json!({"head_sha": head, "auto_trigger_checks": []});
    for (method, path) in operations {
        // When
        let hidden = installed
            .call_json(method.clone(), &format!("repos/acme/private/{path}"), &body)
            .await;
        let denied = narrow
            .call_json(method.clone(), &format!("repos/acme/public/{path}"), &body)
            .await;
        // Then
        assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{method} {path}");
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_ne!(denied.header("x-accepted-github-permissions"), "");
    }
}

#[tokio::test]
async fn deleting_a_repository_drops_its_suite_preferences() {
    // Given acme/public with suite preferences
    let server = start().await;
    let off = json!({"auto_trigger_checks": [{"app_id": OTHER_APP_ID, "setting": false}]});
    checked(
        &GoGithub::enterprise(&server)
            .with_token(OTHER_TOKEN)
            .call_json(Method::PATCH, PREFERENCES, &off)
            .await,
        200,
        "checks/set-suites-preferences",
    );
    let store = &server.server.services().store;
    let held = |store: &hubdouble_store::Store| {
        store
            .view(|tx| {
                Ok(tx
                    .table::<SuitePreferences>()
                    .get(fixture::PUBLIC_REPO_ID)
                    .is_some())
            })
            .unwrap_or_else(|e| panic!("read the preferences: {e}"))
    };
    assert!(held(store));
    // When the repository is deleted
    store
        .update(|tx| {
            let repo = tx
                .table::<Repos>()
                .get(fixture::PUBLIC_REPO_ID)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            tx.delete(&Deleted::Repo(repo))
        })
        .unwrap_or_else(|e| panic!("delete acme/public: {e}"));
    // Then no preference row is left
    assert!(!held(store));
}
