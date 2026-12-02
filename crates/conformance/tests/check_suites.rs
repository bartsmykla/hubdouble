use http::{Method, StatusCode};
use hubdouble_api_checks::SuitePreferences;
use hubdouble_git::{Commit, EntryMode, FileChange, ObjectData, Signature};
use hubdouble_model::{Access, ApiError, Timestamp, Token, TokenKind};
use hubdouble_store::{Deleted, Repos, Tokens};
use hubdouble_testkit::{Answer, Delivery, GoGithub, TestServer, fixture, validate};
use serde_json::{Value, json};

const TOKEN: &str = "ghs_check_suites_installation";
const NARROW: &str = "ghs_check_suites_without_checks";
const OTHER_TOKEN: &str = "ghs_check_suites_other_app";
const OTHER_APP_ID: i64 = 4002;
const OTHER_INSTALLATION_ID: i64 = 5002;
const SUITES: &str = "repos/acme/public/check-suites";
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
        if entry["kind"] == "repository" && entry["name"] == fixture::PUBLIC_REPO {
            entry["collaborators"] = json!([{"login": fixture::CAROL, "permission": "write"}]);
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
    start_with(TestServer::builder(), entries()).await
}

async fn start_with(builder: hubdouble_testkit::Builder, entries: Vec<Value>) -> TestServer {
    let mut builder = builder.register(hubdouble_api_checks::register);
    for entry in entries {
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

fn ids(list: &Value) -> Vec<i64> {
    list["check_runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|run| run["id"].as_i64())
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
async fn an_app_creates_its_suite_once_and_no_event_goes_out() {
    // Given the fixture App's automatic suites are off and the feature branch is pushed
    let server = start().await;
    let client = app_client(&server);
    let off = json!({"auto_trigger_checks": [{"app_id": fixture::APP_ID, "setting": false}]});
    checked(
        &client.call_json(Method::PATCH, PREFERENCES, &off).await,
        200,
        "checks/set-suites-preferences",
    );
    let head = push_feature(&server);
    drain(&server).await;
    // When the App creates its suite on the head twice
    let body = json!({"head_sha": head});
    let created = checked(
        &client.post(SUITES, &body).await,
        201,
        "checks/create-suite",
    );
    let again = checked(
        &client.post(SUITES, &body).await,
        200,
        "checks/create-suite",
    );
    let all = drain(&server).await;
    // Then the second call answers the first suite, as the docs describe, and no event goes out
    assert_eq!(again["id"], created["id"]);
    assert_eq!(created["app"]["id"], fixture::APP_ID);
    assert_eq!(created["head_sha"], head);
    assert_eq!(created["head_branch"], "feature");
    assert_eq!(created["status"], "queued");
    assert_eq!(created["conclusion"], Value::Null);
    assert_eq!(created["after"], head);
    assert_eq!(created["latest_check_runs_count"], 0);
    assert!(
        all.iter()
            .all(|d| d.header("x-github-event") != "check_suite"),
        "a created suite sends no check_suite event"
    );
}

#[tokio::test]
async fn a_suite_create_refuses_what_github_refuses() {
    // Given
    let server = start().await;
    let unknown = json!({"head_sha": "0000000000000000000000000000000000000001"});
    let branch = json!({"head_sha": "main"});
    // When
    let missing = app_client(&server).post(SUITES, &unknown).await;
    let named = app_client(&server).post(SUITES, &branch).await;
    let person = GoGithub::enterprise(&server)
        .with_token(fixture::ALICE_TOKEN)
        .post(SUITES, &json!({"head_sha": "main"}))
        .await;
    // Then a head that names no commit is 422, and a person's token is refused
    assert_eq!(missing.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(named.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(person.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_suite_reads_back_with_its_runs_as_github_orders_them() {
    // Given three runs in one suite, two of them named build
    let server = start().await;
    let client = app_client(&server);
    let head = push_feature(&server);
    let run = |name: &str, conclusion: Option<&str>| {
        let mut body = json!({"name": name, "head_sha": head});
        if let Some(conclusion) = conclusion {
            body["conclusion"] = json!(conclusion);
        }
        body
    };
    let mut made = Vec::new();
    for (name, conclusion) in [("build", Some("failure")), ("lint", None), ("build", None)] {
        let answer = client
            .post("repos/acme/public/check-runs", &run(name, conclusion))
            .await;
        made.push(checked(&answer, 201, "checks/create"));
    }
    let suite = made[0]["check_suite"]["id"].as_i64().unwrap_or_default();
    let runs = |query: &str| format!("{SUITES}/{suite}/check-runs?{query}");
    // When
    let got = checked(
        &client.get(&format!("{SUITES}/{suite}")).await,
        200,
        "checks/get-suite",
    );
    let latest = checked(&client.get(&runs("")).await, 200, "checks/list-for-suite");
    let all = checked(
        &client.get(&runs("filter=all")).await,
        200,
        "checks/list-for-suite",
    );
    let named = checked(
        &client.get(&runs("filter=all&check_name=build")).await,
        200,
        "checks/list-for-suite",
    );
    let queued = checked(
        &client.get(&runs("status=queued")).await,
        200,
        "checks/list-for-suite",
    );
    let bogus = checked(
        &client.get(&runs("status=bogus")).await,
        200,
        "checks/list-for-suite",
    );
    let paged = client.get(&runs("filter=all&per_page=1")).await;
    let elsewhere = client
        .get(&format!("repos/acme/private/check-suites/{suite}"))
        .await;
    let absent = client.get(&format!("{SUITES}/999999")).await;
    let suffixed = client.get(&format!("{SUITES}/{suite}oops")).await;
    let suffixed_runs = client
        .get(&format!("{SUITES}/{suite}oops/check-runs"))
        .await;
    let absent_runs = client.get(&format!("{SUITES}/999999/check-runs")).await;
    let huge_runs = client
        .get(&format!("{SUITES}/99999999999999999999/check-runs"))
        .await;
    let negative_runs = client.get(&format!("{SUITES}/-{suite}/check-runs")).await;
    let tabbed = client.get(&format!("{SUITES}/%09{suite}")).await;
    let spaced = client.get(&format!("{SUITES}/%C2%A0{suite}")).await;
    // Then the latest runs list oldest first and every run newest first, as live cli/cli does
    let id = |n: usize| made[n]["id"].as_i64().unwrap_or_default();
    assert_eq!(got["id"], suite);
    assert_eq!(got["head_sha"], head);
    assert_eq!(got["latest_check_runs_count"], 2);
    assert_eq!(got["status"], "queued");
    assert_eq!(ids(&latest), [id(1), id(2)]);
    assert_eq!(latest["total_count"], 2);
    assert_eq!(ids(&all), [id(2), id(1), id(0)]);
    assert_eq!(ids(&named), [id(2), id(0)]);
    assert_eq!(ids(&queued), [id(1), id(2)]);
    assert_eq!(bogus["total_count"], 0);
    assert_eq!(ids(&checked(&paged, 200, "checks/list-for-suite")), [id(2)]);
    assert!(paged.header("link").contains("rel=\"next\""));
    assert_eq!(latest["check_runs"][0]["check_suite"]["id"], suite);
    assert_eq!(elsewhere.status, StatusCode::NOT_FOUND);
    assert_eq!(absent.status, StatusCode::NOT_FOUND);
    // Then a suite read takes the leading digits of its ID and the run list does not, as live cli/cli answers
    assert_eq!(checked(&suffixed, 200, "checks/get-suite")["id"], suite);
    assert_eq!(suffixed_runs.status, StatusCode::NOT_FOUND);
    // Then a suite read skips ASCII white space only, and a missing suite names its operation's docs, as live cli/cli answers
    assert_eq!(checked(&tabbed, 200, "checks/get-suite")["id"], suite);
    assert_eq!(spaced.status, StatusCode::NOT_FOUND);
    let docs = |answer: &Answer| answer.json()["documentation_url"].clone();
    assert_eq!(
        docs(&absent),
        "https://docs.github.com/rest/checks/suites#get-a-check-suite"
    );
    assert_eq!(
        docs(&absent_runs),
        "https://docs.github.com/rest/checks/runs#list-check-runs-in-a-check-suite"
    );
    assert_eq!(docs(&suffixed_runs), "https://docs.github.com/rest");
    assert_eq!(docs(&negative_runs), "https://docs.github.com/rest");
    assert_eq!(docs(&huge_runs), docs(&absent_runs));
}

#[tokio::test]
async fn a_person_needs_admin_rights_to_set_preferences() {
    // Given carol, who may write to acme/public but not administer it, and alice, its admin
    let server = start().await;
    let body = json!({"auto_trigger_checks": [{"app_id": fixture::APP_ID, "setting": false}]});
    let set = |token: &'static str| {
        let client = GoGithub::enterprise(&server).with_token(token);
        let body = body.clone();
        async move { client.call_json(Method::PATCH, PREFERENCES, &body).await }
    };
    // When
    let carol = set(fixture::CAROL_TOKEN).await;
    let alice = set(fixture::ALICE_TOKEN).await;
    // Then
    assert_eq!(carol.status, StatusCode::FORBIDDEN);
    assert_eq!(alice.status, StatusCode::OK);
}

#[tokio::test]
async fn every_suite_operation_hides_unseen_repositories_and_needs_its_permission() {
    // Given
    let server = start().await;
    let head = push_feature(&server);
    let operations = [
        (Method::POST, "check-suites".to_owned()),
        (Method::PATCH, "check-suites/preferences".to_owned()),
        (Method::GET, "check-suites/1".to_owned()),
        (Method::GET, "check-suites/1/check-runs".to_owned()),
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

#[tokio::test]
async fn an_annotated_tag_id_names_no_commit_for_the_checks_api_only() {
    // Given the ID of the annotated tag v1.0.0 and the commit it peels to
    let server = start().await;
    let services = server.server.services();
    let (tag, commit) = services
        .store
        .view(|tx| {
            let tag = services
                .git
                .resolve_ref(tx, fixture::PUBLIC_REPO_ID, "refs/tags/v1.0.0")?;
            let commit = services
                .git
                .peel_to_commit(tx, fixture::PUBLIC_REPO_ID, tag)?;
            Ok::<_, ApiError>((tag.to_string(), commit.to_string()))
        })
        .unwrap_or_else(|e| panic!("resolve v1.0.0: {e}"));
    let client = app_client(&server);
    // When a suite and a run are created on the tag's ID, and the commit's runs are listed by it
    let suite = client.post(SUITES, &json!({"head_sha": tag})).await;
    let run = client
        .post(
            "repos/acme/public/check-runs",
            &json!({"name": "build", "head_sha": tag}),
        )
        .await;
    let listed = client
        .get(&format!("repos/acme/public/commits/{tag}/check-runs"))
        .await;
    let by_name = client
        .get("repos/acme/public/commits/v1.0.0/check-runs")
        .await;
    let reader = GoGithub::enterprise(&server).with_token(fixture::ALICE_TOKEN);
    let combined = reader
        .get(&format!("repos/acme/public/commits/{tag}/status"))
        .await;
    let statuses = reader
        .get(&format!("repos/acme/public/commits/{tag}/statuses"))
        .await;
    // Then each checks call answers 422 and the status reads 200, as live GitHub answers for git/git's annotated tag v2.47.0, and the tag's name still peels
    assert_ne!(tag, commit);
    assert_eq!(suite.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(run.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(listed.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(by_name.status, StatusCode::OK);
    assert_eq!(combined.status, StatusCode::OK);
    assert_eq!(statuses.status, StatusCode::OK);
}

#[tokio::test]
async fn a_suite_lists_the_pull_requests_whose_base_is_a_fork_newest_first() {
    // Given two forks of acme/public, each with a pull request from acme:feature, the higher fork's opened last, as edisplay/githubcli pull request 1 has cli/cli:trunk as its head
    let mut seed = entries();
    for (id, owner) in [(3301, fixture::BOB), (3302, fixture::CAROL)] {
        seed.push(
            json!({"kind": "repository", "id": id, "owner": owner, "name": "public",
            "visibility": "public", "fork_of": "acme/public"}),
        );
    }
    for (id, owner) in [(9002, fixture::BOB), (9003, fixture::CAROL)] {
        seed.push(json!({"kind": "pull_request", "id": id,
            "repository": format!("{owner}/public"), "user": owner, "title": "Take the feature",
            "head": "acme:feature", "head_repo": "acme/public", "base": "main"}));
    }
    let builder = TestServer::builder().register(hubdouble_api_pulls::register);
    let server = start_with(builder, seed).await;
    let client = app_client(&server);
    let head = push_feature(&server);
    let suites = format!(
        "repos/acme/public/commits/{head}/check-suites?app_id={}",
        fixture::APP_ID
    );
    // When
    let listed = checked(
        &client.get(&suites).await,
        200,
        "checks/list-suites-for-ref",
    );
    let suite = listed["check_suites"][0]["id"].as_i64().unwrap_or_default();
    let got = checked(
        &client.get(&format!("{SUITES}/{suite}")).await,
        200,
        "checks/get-suite",
    );
    // Then each fork's pull request is listed with the fork as its base, newest first, as live cli/cli suite 126381771843 lists its 27
    let pulls = got["pull_requests"].as_array().cloned().unwrap_or_default();
    let bases: Vec<&Value> = pulls.iter().map(|p| &p["base"]["repo"]["id"]).collect();
    assert_eq!(bases, [&json!(3302), &json!(3301)]);
    let ids: Vec<i64> = pulls.iter().filter_map(|p| p["id"].as_i64()).collect();
    assert!(ids.windows(2).all(|w| w[0] > w[1]), "{ids:?}");
    let pull = &pulls[0];
    assert_eq!(pull["number"], 1);
    assert_eq!(pull["head"]["repo"]["id"], fixture::PUBLIC_REPO_ID);
    assert_eq!(pull["head"]["sha"], head);
    assert!(
        pull["url"]
            .as_str()
            .is_some_and(|url| url.ends_with("/repos/carol/public/pulls/1"))
    );
}

#[tokio::test]
async fn an_older_suite_keeps_the_pull_request_of_its_branch() {
    // Given a pull request from feature and a check run on its head before a push, as microsoft/vscode suite 126637396714 lists pull request 351564 after its head moved on
    let mut seed = entries();
    seed.push(json!({"kind": "pull_request", "repository": "acme/public",
        "user": fixture::ALICE, "title": "Ship the feature", "head": "feature", "base": "main"}));
    let builder = TestServer::builder().register(hubdouble_api_pulls::register);
    let server = start_with(builder, seed).await;
    let client = app_client(&server);
    let services = server.server.services();
    let old = services
        .store
        .view(|tx| {
            Ok(services
                .git
                .resolve_ref(tx, fixture::PUBLIC_REPO_ID, "refs/heads/feature")?
                .to_string())
        })
        .unwrap_or_else(|e| panic!("resolve feature: {e}"));
    let run = checked(
        &client
            .post(
                "repos/acme/public/check-runs",
                &json!({"name": "build", "head_sha": old}),
            )
            .await,
        201,
        "checks/create",
    );
    let suite = run["check_suite"]["id"].as_i64().unwrap_or_default();
    // When feature moves on
    let new = push_feature(&server);
    let got = checked(
        &client.get(&format!("{SUITES}/{suite}")).await,
        200,
        "checks/get-suite",
    );
    let runs = checked(
        &client.get(&format!("{SUITES}/{suite}/check-runs")).await,
        200,
        "checks/list-for-suite",
    );
    let signed = client.get(&format!("{SUITES}/+{suite}")).await;
    let signed_runs = client.get(&format!("{SUITES}/+{suite}/check-runs")).await;
    // Then the old suite and its run still list the pull request at its new head
    assert_eq!(got["head_sha"], old);
    assert_eq!(got["pull_requests"][0]["number"], 1);
    assert_eq!(got["pull_requests"][0]["head"]["sha"], new);
    assert_eq!(runs["check_runs"][0]["pull_requests"][0]["number"], 1);
    // Then a signed suite ID reads the suite and not its runs, as live cli/cli answers
    assert_eq!(checked(&signed, 200, "checks/get-suite")["id"], suite);
    assert_eq!(signed_runs.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_suite_made_before_its_commit_is_pushed_takes_the_first_push() {
    // Given a commit that no ref points to yet, and the App's suite on it
    let server = start().await;
    let client = app_client(&server);
    let services = server.server.services();
    let (tip, commit) = services
        .store
        .view(|tx| {
            let git = &services.git;
            let tip = git.resolve_ref(tx, fixture::PUBLIC_REPO_ID, "refs/heads/feature")?;
            let head = git.peel_to_commit(tx, fixture::PUBLIC_REPO_ID, tip)?;
            let ObjectData::Commit(parent) = git.object(tx, fixture::PUBLIC_REPO_ID, head)?.data
            else {
                return Err(ApiError::internal("feature is no commit"));
            };
            let commit = git.write_commit(
                tx,
                fixture::PUBLIC_REPO_ID,
                &Commit {
                    tree: parent.tree,
                    parents: vec![tip],
                    author: Signature::seed(),
                    committer: Signature::seed(),
                    message: "Not pushed yet".to_owned(),
                    gpg_signature: None,
                },
            )?;
            Ok((tip, commit))
        })
        .unwrap_or_else(|e| panic!("write a commit: {e}"));
    let made = checked(
        &client
            .post(SUITES, &json!({"head_sha": commit.to_string()}))
            .await,
        201,
        "checks/create-suite",
    );
    // When feature moves to the commit
    services
        .store
        .update(|tx| {
            services.git.update_ref(
                tx,
                fixture::PUBLIC_REPO_ID,
                fixture::ALICE_ID,
                "refs/heads/feature",
                Some(tip),
                Some(commit),
                false,
            )?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("move feature: {e}"));
    let got = checked(
        &client.get(&format!("{SUITES}/{}", made["id"])).await,
        200,
        "checks/get-suite",
    );
    // Then the suite takes the before and after of that push, as plan section 4.5 says of every suite on a commit
    assert_eq!(made["before"], Value::Null);
    assert_eq!(got["before"], tip.to_string());
    assert_eq!(got["after"], commit.to_string());
}

#[tokio::test]
async fn an_app_turned_back_on_gets_the_suites_of_pushes_again() {
    // Given the fixture App turned off and then on again
    let server = start().await;
    let client = app_client(&server);
    for setting in [false, true] {
        let body =
            json!({"auto_trigger_checks": [{"app_id": fixture::APP_ID, "setting": setting}]});
        checked(
            &client.call_json(Method::PATCH, PREFERENCES, &body).await,
            200,
            "checks/set-suites-preferences",
        );
    }
    drain(&server).await;
    // When the feature branch is pushed
    push_feature(&server);
    let all = drain(&server).await;
    // Then the App is asked for its suite again, as setting true enables it
    let requested = suites_requested(&all);
    assert_eq!(requested.len(), 1);
    assert_eq!(requested[0]["installation"]["id"], fixture::INSTALLATION_ID);
}
