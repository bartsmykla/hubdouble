#![expect(
    clippy::unwrap_used,
    reason = "tests fail immediately when an answer and its contract differ"
)]

use std::collections::BTreeMap;

use http::{Method, StatusCode};
use hubdouble_model::{Access, Timestamp, Token, TokenKind};
use hubdouble_store::{Repos, Tokens};
use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const VARIABLES: &str = "repos/acme/public/actions/variables";
const NONE: [&str; 0] = [];
const PRIVATE_VARIABLES: &str = "repos/acme/private/actions/variables";
const PUBLIC_ONLY: &str = "ghp_variables_alice_public_repo_00000000";
const STAGE: &str = "repos/acme/public/environments/stage%2Fone/variables";
const ORG_VARIABLES: &str = "orgs/acme/actions/variables";
const APP_ID: i64 = 4010;
const INSTALLATION_ID: i64 = 5010;
const OUTSIDE_REPO_ID: i64 = 3010;
const WRITER: &str = "ghs_variables_writer";
const METADATA: &str = "ghs_variables_metadata_only";
const NARROWED: &str = "ghs_variables_narrowed_to_private";
const MEMBER_ORG: &str = "ghp_variables_bob_admin_org_0000000000000";
const USER_TOKEN: &str = "ghu_variables_alice_of_the_narrow_app";
const NARROW_APP_ID: i64 = 4011;
const NARROW_INSTALLATION_ID: i64 = 5011;
const ORG_ONLY: &str = "ghp_variables_admin_org_only_000000000000";

async fn start(extra: Vec<Value>) -> TestServer {
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for entry in fixture::seed().into_iter().chain(extra) {
        builder = builder.entry(entry);
    }
    builder.start().await
}

async fn server() -> TestServer {
    server_with(Vec::new()).await
}

async fn server_with(extra: Vec<Value>) -> TestServer {
    let permissions = json!({"actions_variables": "write", "environments": "write",
        "organization_actions_variables": "write", "metadata": "read"});
    let mut entries = vec![
        json!({"kind": "app", "id": APP_ID, "slug": "variables", "owner": fixture::ORG,
               "public_key": fixture::APP_PUBLIC_KEY, "permissions": permissions, "events": []}),
        json!({"kind": "installation", "id": INSTALLATION_ID, "app": "variables",
               "account": fixture::ORG, "repository_selection": "all", "permissions": permissions}),
        json!({"kind": "environment", "repository": "acme/public", "name": "stage/one"}),
        json!({"kind": "environment", "repository": "acme/private", "name": "stage/one"}),
        json!({"kind": "repository", "id": OUTSIDE_REPO_ID, "owner": fixture::BOB, "name": "own"}),
    ];
    entries.extend(extra);
    let server = start(entries).await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            for (token, permissions) in [
                (WRITER, BTreeMap::new()),
                (
                    METADATA,
                    BTreeMap::from([("metadata".to_owned(), Access::Read)]),
                ),
            ] {
                let id = tx.next_id();
                tx.table_mut::<Tokens>().insert(Token {
                    id,
                    token: token.to_owned(),
                    kind: TokenKind::Installation,
                    app_id: Some(APP_ID),
                    installation_id: Some(INSTALLATION_ID),
                    user_id: None,
                    repo_ids: None,
                    permissions,
                    scopes: Vec::new(),
                    expires_at: None,
                    revoked: false,
                    owner_seeded: true,
                    created_at: Timestamp::SEED,
                })?;
            }
            Ok(())
        })
        .unwrap();
    server
}

fn personal(server: &TestServer, token: &str, user: i64, scopes: &[&str]) -> GoGithub {
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: token.to_owned(),
                kind: TokenKind::Personal,
                app_id: None,
                installation_id: None,
                user_id: Some(user),
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
                expires_at: None,
                revoked: false,
                owner_seeded: true,
                created_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap();
    GoGithub::new(server).with_token(token)
}

fn alice(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(fixture::ALICE_TOKEN)
}

fn writer(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(WRITER)
}

async fn send(client: &GoGithub, method: Method, path: &str, body: &Value) -> Answer {
    client.call_json(method, path, body).await
}

async fn created(client: &GoGithub, path: &str, body: &Value) {
    let answer = send(client, Method::POST, path, body).await;
    assert_eq!(answer.status, StatusCode::CREATED, "{path} {body}");
    assert_eq!(answer.json(), json!({}));
}

async fn no_content(client: &GoGithub, method: Method, path: &str, body: &Value) {
    let answer = send(client, method.clone(), path, body).await;
    assert_eq!(
        answer.status,
        StatusCode::NO_CONTENT,
        "{method} {path} {body}"
    );
    assert!(answer.body.is_empty());
}

async fn status(client: &GoGithub, method: Method, path: &str, body: &Value) -> StatusCode {
    send(client, method, path, body).await.status
}

fn names(list: &Value) -> Vec<&str> {
    list["variables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn variable_lists_page_by_ten_and_at_most_thirty() {
    // Given 31 variables of acme/public, of its environment stage/one and of acme, for every
    // repository
    let mut extra = Vec::new();
    for i in 0..31 {
        let name = format!("V{i:02}");
        extra.push(json!({"kind": "actions_variable", "repository": "acme/public", "name": name, "value": "x"}));
        extra.push(
            json!({"kind": "actions_variable", "repository": "acme/public",
                          "environment": "stage/one", "name": name, "value": "x"}),
        );
        extra.push(json!({"kind": "actions_variable", "organization": "acme", "name": name, "value": "x", "visibility": "all"}));
    }
    let server = server_with(extra).await;
    let client = writer(&server);

    for path in [
        VARIABLES.to_owned(),
        "repos/acme/public/actions/organization-variables".to_owned(),
        STAGE.to_owned(),
        ORG_VARIABLES.to_owned(),
    ] {
        // When each list is read without per_page, and with per_page above 30
        let first = client.get(&path).await;
        let most = client.get(&format!("{path}?per_page=100")).await;

        // Then the first holds 10 of 31 sorted by name, as live Kong/kong-mesh-gui did,
        // and the second the documented maximum of 30
        assert_eq!(first.status, StatusCode::OK);
        let body = first.json();
        assert_eq!(body["total_count"], 31);
        assert_eq!(
            names(&body),
            (0..10).map(|i| format!("V{i:02}")).collect::<Vec<_>>()
        );
        assert!(
            first.header("link").contains("page=4>; rel=\"last\""),
            "{path}"
        );
        let second = client.get(&format!("{path}?page=2")).await.json();
        assert_eq!(
            names(&second),
            (10..20).map(|i| format!("V{i:02}")).collect::<Vec<_>>()
        );
        let body = most.json();
        assert_eq!(body["variables"].as_array().unwrap().len(), 30);
        assert!(
            most.header("link").contains("page=2>; rel=\"last\""),
            "{path}"
        );
    }
}

#[tokio::test]
async fn a_repository_variable_is_created_renamed_and_deleted_by_name_without_case() {
    // Given an installation with actions_variables write on acme/public
    let server = server().await;
    let client = writer(&server);

    // When a variable is created in lower case, and created again in upper case
    created(&client, VARIABLES, &json!({"name": "mode", "value": "one"})).await;
    let again = send(
        &client,
        Method::POST,
        VARIABLES,
        &json!({"name": "MODE", "value": "two"}),
    )
    .await;

    // Then the second answers 409, which gh's `variable set` reads as "exists, so update"
    assert_eq!(again.status, StatusCode::CONFLICT);
    let read = client.get(&format!("{VARIABLES}/Mode")).await;
    assert_eq!(read.status, StatusCode::OK);
    let read = read.json();
    assert_eq!(read["name"], "MODE");
    assert_eq!(read["value"], "one");

    // When it is renamed and changed a minute later
    server.clock.advance(60);
    no_content(
        &client,
        Method::PATCH,
        &format!("{VARIABLES}/mode"),
        &json!({"name": "level", "value": "two"}),
    )
    .await;

    // Then only the new name answers, with the old creation time
    assert_eq!(
        client.get(&format!("{VARIABLES}/MODE")).await.status,
        StatusCode::NOT_FOUND
    );
    let renamed = client.get(&format!("{VARIABLES}/LEVEL")).await.json();
    assert_eq!(renamed["value"], "two");
    assert_eq!(renamed["created_at"], read["created_at"]);
    assert_ne!(renamed["updated_at"], read["updated_at"]);
    let listed = client.get(VARIABLES).await.json();
    assert_eq!(listed["total_count"], 1);
    assert_eq!(listed["variables"][0], renamed);

    // When it is renamed to a name another variable has
    created(&client, VARIABLES, &json!({"name": "other", "value": "x"})).await;
    let taken = send(
        &client,
        Method::PATCH,
        &format!("{VARIABLES}/level"),
        &json!({"name": "Other"}),
    )
    .await;

    // Then that is refused with the 422 that docs/fidelity.md records, no live sample being
    // possible without a write, and nothing changes
    assert_eq!(taken.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(client.get(VARIABLES).await.json()["total_count"], 2);

    // When it is deleted, twice
    no_content(
        &client,
        Method::DELETE,
        &format!("{VARIABLES}/level"),
        &json!(null),
    )
    .await;

    // Then the second delete finds nothing
    assert_eq!(
        client
            .call(Method::DELETE, &format!("{VARIABLES}/level"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(client.get(VARIABLES).await.json()["total_count"], 1);
}

#[tokio::test]
async fn names_and_values_follow_githubs_rules_for_variables() {
    // Given a repository, an environment and an organization
    let server = server().await;
    let client = writer(&server);
    let org = json!({"visibility": "all"});

    for path in [VARIABLES, STAGE, ORG_VARIABLES] {
        // When names that the docs forbid are sent: other characters, a GITHUB_ prefix in any
        // case, a leading digit, and no name
        for name in ["A-B", "A B", "GITHUB_TOKEN", "github_x", "1ST", ""] {
            let mut body = json!({"name": name, "value": "x"});
            body.as_object_mut()
                .unwrap()
                .extend(org.as_object().unwrap().clone());
            // Then each is refused
            assert_eq!(
                status(&client, Method::POST, path, &body).await,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{path} {name}"
            );
        }

        // When a value above the documented 48 KB is sent, or none
        let big = "x".repeat(48 * 1024 + 1);
        for body in [
            json!({"name": "BIG", "value": big}),
            json!({"name": "NONE"}),
        ] {
            let mut body = body;
            body.as_object_mut()
                .unwrap()
                .extend(org.as_object().unwrap().clone());
            // Then it is refused
            assert_eq!(
                status(&client, Method::POST, path, &body).await,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{path}"
            );
        }

        // When the names the rules allow are sent: underscores and digits after the first byte
        for name in ["_LEAD", "a1_b2", "GITHUBX"] {
            let mut body = json!({"name": name, "value": "x"});
            body.as_object_mut()
                .unwrap()
                .extend(org.as_object().unwrap().clone());
            // Then each is created and listed in upper case
            created(&client, path, &body).await;
        }
        let listed = client.get(path).await.json();
        let mut names: Vec<&str> = listed["variables"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["A1_B2", "GITHUBX", "_LEAD"], "{path}");
    }
}

#[tokio::test]
async fn an_environment_holds_its_own_variables_found_by_an_encoded_name_without_case() {
    // Given acme/public with the environment stage/one and a repository variable MODE
    let server = server().await;
    let client = writer(&server);
    created(
        &client,
        VARIABLES,
        &json!({"name": "MODE", "value": "repo"}),
    )
    .await;

    // When the environment gets its own MODE, through the name in another case
    created(
        &client,
        "repos/acme/public/environments/STAGE%2FONE/variables",
        &json!({"name": "mode", "value": "env"}),
    )
    .await;

    // Then each scope answers its own value
    let env = client.get(&format!("{STAGE}/MODE")).await;
    assert_eq!(env.status, StatusCode::OK);
    assert_eq!(env.json()["value"], "env");
    assert_eq!(
        client.get(&format!("{VARIABLES}/MODE")).await.json()["value"],
        "repo"
    );
    let listed = client.get(STAGE).await.json();
    assert_eq!(listed["total_count"], 1);
    assert_eq!(client.get(VARIABLES).await.json()["total_count"], 1);
    let other = client
        .get("repos/acme/private/environments/stage%2Fone/variables")
        .await
        .json();
    assert_eq!(other["total_count"], 0);

    // When it is updated and deleted
    no_content(
        &client,
        Method::PATCH,
        &format!("{STAGE}/mode"),
        &json!({"value": "changed"}),
    )
    .await;
    assert_eq!(
        client.get(&format!("{STAGE}/MODE")).await.json()["value"],
        "changed"
    );
    no_content(
        &client,
        Method::DELETE,
        &format!("{STAGE}/MODE"),
        &json!(null),
    )
    .await;

    // Then it is gone, and the repository variable stays
    assert_eq!(
        client.get(&format!("{STAGE}/MODE")).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(client.get(VARIABLES).await.json()["total_count"], 1);

    // When an environment that does not exist is named, as the environment routes answer it
    let missing = "repos/acme/public/environments/missing/variables";
    for (method, path) in [
        (Method::GET, missing.to_owned()),
        (Method::POST, missing.to_owned()),
        (Method::GET, format!("{missing}/MODE")),
        (Method::PATCH, format!("{missing}/MODE")),
        (Method::DELETE, format!("{missing}/MODE")),
    ] {
        // Then each answers 404
        let body = json!({"name": "MODE", "value": "x"});
        assert_eq!(
            status(&client, method.clone(), &path, &body).await,
            StatusCode::NOT_FOUND,
            "{method} {path}"
        );
    }
    assert_eq!(
        alice(&server)
            .get("repos/acme/public/environments/missing")
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

async fn org_names(client: &GoGithub, repo: &str) -> Vec<String> {
    let listed = client
        .get(&format!("repos/acme/{repo}/actions/organization-variables"))
        .await;
    assert_eq!(listed.status, StatusCode::OK);
    listed.json()["variables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap().to_owned())
        .collect()
}

async fn selected(client: &GoGithub, name: &str) -> Vec<i64> {
    let answer = client
        .get(&format!("{ORG_VARIABLES}/{name}/repositories"))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let body = answer.json();
    let ids: Vec<i64> = body["repositories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert_eq!(body["total_count"], ids.len());
    ids
}

#[tokio::test]
async fn an_organization_variable_reaches_the_repositories_it_selects() {
    // Given an installation with organization_actions_variables write on acme
    let server = server().await;
    let client = writer(&server);
    let (public, private) = (fixture::PUBLIC_REPO_ID, fixture::PRIVATE_REPO_ID);

    // When a variable is created for the selected acme/public
    created(
        &client,
        ORG_VARIABLES,
        &json!({"name": "shared", "value": "1", "visibility": "selected",
                "selected_repository_ids": [public]}),
    )
    .await;

    // Then the organization answers it with its visibility and repository link, and only
    // acme/public lists it
    let read = client.get(&format!("{ORG_VARIABLES}/shared")).await;
    assert_eq!(read.status, StatusCode::OK);
    let read = read.json();
    assert_eq!(read["name"], "SHARED");
    assert_eq!(read["value"], "1");
    assert_eq!(read["visibility"], "selected");
    assert_eq!(
        read["selected_repositories_url"],
        format!(
            "{}/orgs/acme/actions/variables/SHARED/repositories",
            server.base
        )
    );
    let listed = client.get(ORG_VARIABLES).await.json();
    assert_eq!(listed["total_count"], 1);
    assert_eq!(listed["variables"][0], read);
    assert_eq!(org_names(&client, "public").await, ["SHARED"]);
    assert_eq!(org_names(&client, "private").await, NONE);
    assert_eq!(selected(&client, "SHARED").await, [public]);

    // When the selection is replaced, then grown and shrunk one repository at a time
    no_content(
        &client,
        Method::PUT,
        &format!("{ORG_VARIABLES}/shared/repositories"),
        &json!({"selected_repository_ids": [private]}),
    )
    .await;
    assert_eq!(selected(&client, "shared").await, [private]);
    assert_eq!(org_names(&client, "public").await, NONE);
    assert_eq!(org_names(&client, "private").await, ["SHARED"]);
    no_content(
        &client,
        Method::PUT,
        &format!("{ORG_VARIABLES}/shared/repositories/{public}"),
        &json!(null),
    )
    .await;
    assert_eq!(selected(&client, "shared").await, [public, private]);
    let second = client
        .get(&format!(
            "{ORG_VARIABLES}/shared/repositories?per_page=1&page=2"
        ))
        .await;
    let body = second.json();
    assert_eq!(body["total_count"], 2);
    assert_eq!(body["repositories"][0]["id"], private);
    assert_eq!(body["repositories"].as_array().unwrap().len(), 1);
    assert!(second.header("link").contains("rel=\"prev\""));
    no_content(
        &client,
        Method::DELETE,
        &format!("{ORG_VARIABLES}/shared/repositories/{private}"),
        &json!(null),
    )
    .await;

    // Then the repositories follow each change
    assert_eq!(selected(&client, "shared").await, [public]);
    assert_eq!(org_names(&client, "public").await, ["SHARED"]);
    assert_eq!(org_names(&client, "private").await, NONE);

    // When a repository outside acme is selected, which the docs allow only for repositories
    // of the organization, with the statuses that docs/fidelity.md records
    for (method, path, body) in [
        (
            Method::PUT,
            format!("{ORG_VARIABLES}/shared/repositories"),
            json!({"selected_repository_ids": [OUTSIDE_REPO_ID]}),
        ),
        (
            Method::POST,
            ORG_VARIABLES.to_owned(),
            json!({"name": "OUT", "value": "1", "visibility": "selected",
                   "selected_repository_ids": [OUTSIDE_REPO_ID]}),
        ),
    ] {
        // Then it is refused
        assert_eq!(
            status(&client, method, &path, &body).await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path}"
        );
    }
    assert_eq!(
        status(
            &client,
            Method::PUT,
            &format!("{ORG_VARIABLES}/shared/repositories/{OUTSIDE_REPO_ID}"),
            &json!(null)
        )
        .await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(selected(&client, "shared").await, [public]);
}

#[tokio::test]
async fn an_organization_variable_follows_a_change_of_its_visibility() {
    // Given an organization variable for the selected acme/public
    let server = server().await;
    let client = writer(&server);
    let public = fixture::PUBLIC_REPO_ID;
    created(
        &client,
        ORG_VARIABLES,
        &json!({"name": "shared", "value": "1", "visibility": "selected",
                "selected_repository_ids": [public]}),
    )
    .await;

    // When the visibility becomes private
    no_content(
        &client,
        Method::PATCH,
        &format!("{ORG_VARIABLES}/shared"),
        &json!({"visibility": "private"}),
    )
    .await;

    // Then only the private repository lists it, the selection is gone, and the four
    // selection routes answer 409
    let read = client.get(&format!("{ORG_VARIABLES}/SHARED")).await.json();
    assert_eq!(read["visibility"], "private");
    assert!(read.get("selected_repositories_url").is_none());
    assert_eq!(org_names(&client, "public").await, NONE);
    assert_eq!(org_names(&client, "private").await, ["SHARED"]);
    for (method, path) in [
        (Method::GET, format!("{ORG_VARIABLES}/shared/repositories")),
        (Method::PUT, format!("{ORG_VARIABLES}/shared/repositories")),
        (
            Method::PUT,
            format!("{ORG_VARIABLES}/shared/repositories/{public}"),
        ),
        (
            Method::DELETE,
            format!("{ORG_VARIABLES}/shared/repositories/{public}"),
        ),
    ] {
        let body = json!({"selected_repository_ids": [public]});
        assert_eq!(
            status(&client, method.clone(), &path, &body).await,
            StatusCode::CONFLICT,
            "{method} {path}"
        );
    }

    // When the visibility becomes all, and repositories are sent beside it
    let mixed = send(
        &client,
        Method::PATCH,
        &format!("{ORG_VARIABLES}/shared"),
        &json!({"visibility": "all", "selected_repository_ids": [public]}),
    )
    .await;
    assert_eq!(mixed.status, StatusCode::UNPROCESSABLE_ENTITY);
    no_content(
        &client,
        Method::PATCH,
        &format!("{ORG_VARIABLES}/shared"),
        &json!({"visibility": "all", "value": "2"}),
    )
    .await;

    // Then every repository lists it with the new value
    assert_eq!(org_names(&client, "public").await, ["SHARED"]);
    assert_eq!(org_names(&client, "private").await, ["SHARED"]);
    let value = client
        .get("repos/acme/public/actions/organization-variables")
        .await
        .json();
    assert_eq!(value["variables"][0]["value"], "2");
    assert!(value["variables"][0].get("visibility").is_none());

    // When a create leaves out the visibility, or names one twice
    assert_eq!(
        status(
            &client,
            Method::POST,
            ORG_VARIABLES,
            &json!({"name": "NO_VISIBILITY", "value": "1"})
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let again = send(
        &client,
        Method::POST,
        ORG_VARIABLES,
        &json!({"name": "Shared", "value": "1", "visibility": "all"}),
    )
    .await;
    assert_eq!(again.status, StatusCode::CONFLICT);

    // When it is deleted
    no_content(
        &client,
        Method::DELETE,
        &format!("{ORG_VARIABLES}/shared"),
        &json!(null),
    )
    .await;

    // Then no repository lists it
    assert_eq!(org_names(&client, "public").await, NONE);
    assert_eq!(org_names(&client, "private").await, NONE);
    assert_eq!(
        client.get(&format!("{ORG_VARIABLES}/shared")).await.status,
        StatusCode::NOT_FOUND
    );
}

fn routes() -> Vec<(Method, String, Value)> {
    let variable = json!({"name": "NEW", "value": "x", "visibility": "all"});
    let none = json!(null);
    let public = fixture::PUBLIC_REPO_ID;
    vec![
        (Method::GET, VARIABLES.to_owned(), none.clone()),
        (Method::POST, VARIABLES.to_owned(), variable.clone()),
        (Method::GET, format!("{VARIABLES}/SEEDED"), none.clone()),
        (
            Method::PATCH,
            format!("{VARIABLES}/SEEDED"),
            json!({"value": "y"}),
        ),
        (Method::DELETE, format!("{VARIABLES}/SEEDED"), none.clone()),
        (Method::GET, STAGE.to_owned(), none.clone()),
        (Method::POST, STAGE.to_owned(), variable.clone()),
        (Method::GET, format!("{STAGE}/SEEDED"), none.clone()),
        (
            Method::PATCH,
            format!("{STAGE}/SEEDED"),
            json!({"value": "y"}),
        ),
        (Method::DELETE, format!("{STAGE}/SEEDED"), none.clone()),
        (Method::GET, ORG_VARIABLES.to_owned(), none.clone()),
        (Method::POST, ORG_VARIABLES.to_owned(), variable),
        (Method::GET, format!("{ORG_VARIABLES}/SEEDED"), none.clone()),
        (
            Method::PATCH,
            format!("{ORG_VARIABLES}/SEEDED"),
            json!({"value": "y"}),
        ),
        (
            Method::GET,
            format!("{ORG_VARIABLES}/SEEDED/repositories"),
            none.clone(),
        ),
        (
            Method::PUT,
            format!("{ORG_VARIABLES}/SEEDED/repositories"),
            json!({"selected_repository_ids": [public]}),
        ),
        (
            Method::PUT,
            format!("{ORG_VARIABLES}/SEEDED/repositories/{public}"),
            none.clone(),
        ),
        (
            Method::DELETE,
            format!("{ORG_VARIABLES}/SEEDED/repositories/{public}"),
            none.clone(),
        ),
        (Method::DELETE, format!("{ORG_VARIABLES}/SEEDED"), none),
    ]
}

#[tokio::test]
async fn every_variable_route_needs_its_permission_and_hides_an_unseen_repository() {
    // Given a seeded variable in each scope, and the fixture's private repository
    let server = server().await;
    for entry in [
        json!({"repository": "acme/public", "name": "seeded", "value": "1"}),
        json!({"repository": "acme/public", "environment": "stage/one", "name": "seeded", "value": "1"}),
        json!({"organization": "acme", "name": "seeded", "value": "1",
               "visibility": "selected", "repositories": ["acme/public"]}),
    ] {
        assert_eq!(
            server
                .admin(Method::POST, "actions_variable", Some(&entry))
                .await
                .status,
            StatusCode::CREATED
        );
    }
    let metadata = GoGithub::new(&server).with_token(METADATA);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);

    for (method, path, body) in routes() {
        // When a token without the route's permission calls it
        let denied = send(&metadata, method.clone(), &path, &body).await;

        // Then it answers 403 and names the permission
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_ne!(denied.header("x-accepted-github-permissions"), "");

        // When bob, who cannot see acme/private, names it
        if path.starts_with("repos/") {
            let hidden = path.replacen("acme/public", "acme/private", 1);
            let answer = send(&bob, method.clone(), &hidden, &body).await;

            // Then it answers 404
            assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method} {hidden}");
        } else {
            // Then bob, a member who is not an owner, gets 403 for the organization's variables
            let answer = send(&bob, method.clone(), &path, &body).await;
            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method} {path}");
        }
    }

    // When the writer calls each route in turn
    for (method, path, body) in routes() {
        let answer = send(&writer(&server), method.clone(), &path, &body).await;

        // Then each succeeds
        assert!(
            answer.status.is_success(),
            "{method} {path} {}",
            answer.status
        );
    }
}

#[tokio::test]
async fn the_admin_api_reads_and_deletes_an_environment_variable() {
    // Given an environment variable seeded through the admin API
    let server = server().await;
    let entry = json!({"repository": "acme/public", "environment": "STAGE/ONE",
                       "name": "mode", "value": "env"});
    assert_eq!(
        server
            .admin(Method::POST, "actions_variable", Some(&entry))
            .await
            .status,
        StatusCode::CREATED
    );
    let path = "actions/repos/acme/public/environments/stage%2Fone/variables/MODE";

    // When it is read through the admin API and the REST API
    let admin = server.admin(Method::GET, path, None).await;
    let rest = writer(&server).get(&format!("{STAGE}/mode")).await;

    // Then both answer it
    assert_eq!(admin.status, StatusCode::OK);
    assert_eq!(admin.json()["value"], "env");
    assert_eq!(rest.json()["value"], "env");

    // When it is deleted through the admin API
    let deleted = server.admin(Method::DELETE, path, None).await;

    // Then REST no longer finds it
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(
        writer(&server).get(&format!("{STAGE}/mode")).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_startup_seed_holds_an_environment_and_its_variables_in_any_order() {
    // Given a seed file that lists an environment variable before its environment, as the
    // actions kinds apply before the environment kind
    let server = start(vec![
        json!({"kind": "actions_variable", "repository": "acme/public",
               "environment": "Production", "name": "target", "value": "eu"}),
        json!({"kind": "environment", "repository": "acme/public", "name": "production"}),
    ])
    .await;

    // When the variable is read through the environment, in another case
    let read = alice(&server)
        .get("repos/acme/public/environments/PRODUCTION/variables/TARGET")
        .await;

    // Then the server started and answers it
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.json()["value"], "eu");
}

#[tokio::test]
async fn a_repository_that_leaves_the_organization_leaves_its_selection() {
    // Given an organization variable that selects acme/public
    let server = server().await;
    let client = writer(&server);
    created(
        &client,
        ORG_VARIABLES,
        &json!({"name": "shared", "value": "1", "visibility": "selected",
                "selected_repository_ids": [fixture::PUBLIC_REPO_ID]}),
    )
    .await;

    // When acme/public is transferred to bob
    server
        .server
        .services()
        .store
        .update(|tx| {
            let mut repo = (**tx.table::<Repos>().get(fixture::PUBLIC_REPO_ID).unwrap()).clone();
            repo.owner_id = fixture::BOB_ID;
            tx.table_mut::<Repos>().replace(repo)?;
            Ok(())
        })
        .unwrap();

    // Then the organization no longer lists it under the variable
    assert_eq!(selected(&client, "shared").await, Vec::<i64>::new());
}

#[tokio::test]
async fn selecting_a_private_repository_needs_a_token_that_reaches_it() {
    // Given an organization variable for selected repositories, and alice's token with only
    // admin:org, which the docs extend with repo for a private repository
    let server = server().await;
    created(
        &writer(&server),
        ORG_VARIABLES,
        &json!({"name": "shared", "value": "1", "visibility": "selected"}),
    )
    .await;
    let client = personal(&server, ORG_ONLY, fixture::ALICE_ID, &["admin:org"]);
    let path = |id: i64| format!("{ORG_VARIABLES}/shared/repositories/{id}");

    // When the token adds the private and the public repository
    let private = send(
        &client,
        Method::PUT,
        &path(fixture::PRIVATE_REPO_ID),
        &json!(null),
    )
    .await;
    let public = send(
        &client,
        Method::PUT,
        &path(fixture::PUBLIC_REPO_ID),
        &json!(null),
    )
    .await;

    // Then only the public one is added
    assert_eq!(private.status, StatusCode::NOT_FOUND);
    assert_eq!(public.status, StatusCode::NO_CONTENT);
    assert_eq!(
        selected(&writer(&server), "shared").await,
        [fixture::PUBLIC_REPO_ID]
    );

    // When the token names the private repository in a bulk write, a create and an update
    let ids = json!([fixture::PRIVATE_REPO_ID]);
    for (method, path, body) in [
        (
            Method::PUT,
            format!("{ORG_VARIABLES}/shared/repositories"),
            json!({"selected_repository_ids": ids}),
        ),
        (
            Method::POST,
            ORG_VARIABLES.to_owned(),
            json!({"name": "OTHER", "value": "1", "visibility": "selected",
                   "selected_repository_ids": ids}),
        ),
        (
            Method::PATCH,
            format!("{ORG_VARIABLES}/shared"),
            json!({"selected_repository_ids": ids}),
        ),
    ] {
        // Then each is refused
        assert_eq!(
            status(&client, method.clone(), &path, &body).await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{method} {path}"
        );
    }

    // When a token that reaches it selects it, and the admin:org token lists the selection
    no_content(
        &writer(&server),
        Method::PUT,
        &path(fixture::PRIVATE_REPO_ID),
        &json!(null),
    )
    .await;

    // Then the private repository is left out for the token that does not reach it
    assert_eq!(selected(&client, "shared").await, [fixture::PUBLIC_REPO_ID]);
    assert_eq!(
        selected(&writer(&server), "shared").await,
        [fixture::PUBLIC_REPO_ID, fixture::PRIVATE_REPO_ID]
    );

    // When the admin:org token replaces the selection with none
    no_content(
        &client,
        Method::PUT,
        &format!("{ORG_VARIABLES}/shared/repositories"),
        &json!({"selected_repository_ids": []}),
    )
    .await;

    // Then only what it reaches is replaced, as it may not remove the private repository
    assert_eq!(
        selected(&writer(&server), "shared").await,
        [fixture::PRIVATE_REPO_ID]
    );
}

#[tokio::test]
async fn an_organization_member_who_is_no_owner_reads_no_organization_variable() {
    // Given bob, a member of acme who is no owner, with a token that holds admin:org
    let server = server().await;
    let client = personal(&server, MEMBER_ORG, fixture::BOB_ID, &["admin:org", "repo"]);

    // When he lists and creates organization variables
    let listed = client.get(ORG_VARIABLES).await;
    let made = send(
        &client,
        Method::POST,
        ORG_VARIABLES,
        &json!({"name": "X", "value": "1", "visibility": "all"}),
    )
    .await;

    // Then both are refused, as GitHub serves them to organization admins
    assert_eq!(listed.status, StatusCode::FORBIDDEN);
    assert_eq!(made.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_repository_or_environment_variable_reads_only_its_own_fields() {
    // Given a repository and an environment
    let server = server().await;
    let client = writer(&server);

    for path in [VARIABLES, STAGE] {
        // When a create holds an organization visibility no repository has, and an unknown null
        let body = json!({"name": "MODE", "value": "on", "visibility": "internal", "note": null});
        let answer = send(&client, Method::POST, path, &body).await;

        // Then the fields the operation defines are read and the rest is left alone
        assert_eq!(answer.status, StatusCode::CREATED, "{path}");
        assert_eq!(
            client.get(&format!("{path}/MODE")).await.json()["value"],
            "on"
        );
    }
}

#[tokio::test]
async fn the_admin_api_manages_a_variable_seeded_for_an_environment_not_made_yet() {
    // Given an environment variable seeded through the admin API before its environment exists
    let server = server().await;
    let entry = json!({"repository": "acme/public", "environment": "later",
                       "name": "mode", "value": "1"});
    assert_eq!(
        server
            .admin(Method::POST, "actions_variable", Some(&entry))
            .await
            .status,
        StatusCode::CREATED
    );
    let path = "actions/repos/acme/public/environments/later/variables/MODE";

    // When the admin API reads and deletes it
    let read = server.admin(Method::GET, path, None).await;
    let deleted = server.admin(Method::DELETE, path, None).await;

    // Then both find it
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.json()["value"], "1");
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(
        server.admin(Method::GET, path, None).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_seeded_selection_names_each_repository_once() {
    // Given a seed that names acme/public twice for a selected variable
    let server = server().await;
    let entry = json!({"organization": "acme", "name": "shared", "value": "1",
        "visibility": "selected", "repositories": ["acme/public", "ACME/public"]});
    assert_eq!(
        server
            .admin(Method::POST, "actions_variable", Some(&entry))
            .await
            .status,
        StatusCode::CREATED
    );

    // When the selection is listed
    let ids = selected(&writer(&server), "shared").await;

    // Then it holds the repository once
    assert_eq!(ids, [fixture::PUBLIC_REPO_ID]);
}

#[tokio::test]
async fn repository_variables_need_write_access_and_environment_variables_admin() {
    // Given carol with write access to acme/team, which has a variable and an environment with
    // a variable
    let server = start(vec![
        json!({"kind": "repository", "owner": fixture::ORG, "name": "team",
               "collaborators": [{"login": fixture::CAROL, "permission": "write"}]}),
        json!({"kind": "environment", "repository": "acme/team", "name": "prod"}),
        json!({"kind": "actions_variable", "repository": "acme/team", "name": "mode", "value": "1"}),
        json!({"kind": "actions_variable", "repository": "acme/team", "environment": "prod",
               "name": "mode", "value": "1"}),
    ])
    .await;
    let carol = GoGithub::new(&server).with_token(fixture::CAROL_TOKEN);
    let body = json!({"name": "NEW", "value": "1"});
    let repo = "repos/acme/team/actions/variables";
    let env = "repos/acme/team/environments/prod/variables";

    // When she creates, updates and deletes a repository variable
    created(&carol, repo, &body).await;
    no_content(
        &carol,
        Method::PATCH,
        &format!("{repo}/MODE"),
        &json!({"value": "2"}),
    )
    .await;
    no_content(&carol, Method::DELETE, &format!("{repo}/NEW"), &json!(null)).await;

    // Then each is done, as GitHub's guide asks write access for a repository variable
    assert_eq!(carol.get(repo).await.json()["variables"][0]["value"], "2");

    // When she reads, creates, updates and deletes an environment variable, and reads an
    // environment that does not exist
    let missing = carol
        .get("repos/acme/team/environments/missing/variables")
        .await;
    let answers = [
        carol.get(env).await,
        carol.get(&format!("{env}/MODE")).await,
        send(&carol, Method::POST, env, &body).await,
        send(
            &carol,
            Method::PATCH,
            &format!("{env}/MODE"),
            &json!({"value": "2"}),
        )
        .await,
        send(&carol, Method::DELETE, &format!("{env}/MODE"), &json!(null)).await,
    ];

    // Then the missing environment answers 404 before any role check, and each call on the
    // environment is refused, as live `cli/cli` answered a reader of its environment variables
    // "Must have admin rights" without X-Accepted-GitHub-Permissions for a classic token
    // (2026-12-02); the guide asks admin access for an environment of an organization repository
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    for answer in answers {
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
        assert_eq!(answer.header("x-accepted-github-permissions"), "");
    }

    // When alice, an owner of acme, creates one
    let made = send(
        &alice(&server),
        Method::POST,
        "repos/acme/team/environments/prod/variables",
        &body,
    )
    .await;

    // Then it is created
    assert_eq!(made.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_body_that_is_no_object_or_holds_null_changes_nothing() {
    // Given an organization variable for selected repositories and a repository variable
    let server = server().await;
    let client = writer(&server);
    created(
        &client,
        ORG_VARIABLES,
        &json!({"name": "shared", "value": "1", "visibility": "selected",
                "selected_repository_ids": [fixture::PUBLIC_REPO_ID]}),
    )
    .await;
    created(&client, VARIABLES, &json!({"name": "mode", "value": "1"})).await;
    let before = client.get(&format!("{VARIABLES}/MODE")).await.json();
    server.clock.advance(60);

    // When the selection is sent as an array, and a value and a name as null
    let array = send(
        &client,
        Method::PUT,
        &format!("{ORG_VARIABLES}/shared/repositories"),
        &json!([[fixture::PRIVATE_REPO_ID]]),
    )
    .await;
    let nulls = [json!({"value": null}), json!({"name": null, "value": "2"})];
    let mut answers = Vec::new();
    for body in &nulls {
        answers.push(send(&client, Method::PATCH, &format!("{VARIABLES}/mode"), body).await);
    }

    // Then each is refused, and nothing changed
    assert_eq!(array.status, StatusCode::UNPROCESSABLE_ENTITY);
    for answer in answers {
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert_eq!(selected(&client, "shared").await, [fixture::PUBLIC_REPO_ID]);
    assert_eq!(
        client.get(&format!("{VARIABLES}/MODE")).await.json(),
        before
    );
}

#[tokio::test]
async fn environments_that_the_store_tells_apart_keep_their_own_variables() {
    // Given two environments whose names differ only in the case of a letter outside ASCII,
    // which the environment table keeps apart
    let server = server().await;
    for name in ["Äpfel", "äpfel"] {
        let entry = json!({"repository": "acme/public", "name": name});
        assert_eq!(
            server
                .admin(Method::POST, "environment", Some(&entry))
                .await
                .status,
            StatusCode::CREATED
        );
    }
    let client = writer(&server);
    let upper = "repos/acme/public/environments/%C3%84pfel/variables";
    let lower = "repos/acme/public/environments/%C3%A4pfel/variables";

    // When each gets a variable of the same name
    created(&client, upper, &json!({"name": "MODE", "value": "upper"})).await;
    created(&client, lower, &json!({"name": "MODE", "value": "lower"})).await;

    // Then each answers its own
    assert_eq!(
        client.get(&format!("{upper}/MODE")).await.json()["value"],
        "upper"
    );
    assert_eq!(
        client.get(&format!("{lower}/MODE")).await.json()["value"],
        "lower"
    );
}

#[tokio::test]
async fn an_installation_token_selects_only_the_repositories_it_covers() {
    // Given an organization variable for selected repositories, and a token of the
    // installation narrowed to acme/private
    let server = server().await;
    created(
        &writer(&server),
        ORG_VARIABLES,
        &json!({"name": "shared", "value": "1", "visibility": "selected"}),
    )
    .await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: NARROWED.to_owned(),
                kind: TokenKind::Installation,
                app_id: Some(APP_ID),
                installation_id: Some(INSTALLATION_ID),
                user_id: None,
                repo_ids: Some(vec![fixture::PRIVATE_REPO_ID]),
                permissions: BTreeMap::new(),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: true,
                created_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap();
    let client = GoGithub::new(&server).with_token(NARROWED);
    let path = |id: i64| format!("{ORG_VARIABLES}/shared/repositories/{id}");

    // When it adds the public repository it does not cover, then the private one it covers
    let public = send(
        &client,
        Method::PUT,
        &path(fixture::PUBLIC_REPO_ID),
        &json!(null),
    )
    .await;
    let private = send(
        &client,
        Method::PUT,
        &path(fixture::PRIVATE_REPO_ID),
        &json!(null),
    )
    .await;

    // Then only the covered one is added, as an installation token reaches only its repositories
    assert_eq!(public.status, StatusCode::NOT_FOUND);
    assert_eq!(private.status, StatusCode::NO_CONTENT);
    assert_eq!(
        selected(&writer(&server), "shared").await,
        [fixture::PRIVATE_REPO_ID]
    );
}

#[tokio::test]
async fn a_seeded_secret_keeps_the_names_it_took_before() {
    // Given a seed with a secret whose name starts with GITHUB_, which the seed always took
    let server = start(vec![
        json!({"kind": "actions_secret", "repository": "acme/public",
        "name": "GITHUB_DEPLOY_TOKEN"}),
    ])
    .await;

    // When the admin API reads it
    let read = server
        .admin(
            Method::GET,
            "actions/repos/acme/public/secrets/GITHUB_DEPLOY_TOKEN",
            None,
        )
        .await;

    // Then the server started with it
    assert_eq!(read.status, StatusCode::OK);
}

#[tokio::test]
async fn an_app_user_token_selects_only_the_repositories_its_app_is_installed_on() {
    // Given an App installed on acme/private only, alice's user token of that App, and an
    // organization variable for selected repositories
    let permissions = json!({"organization_actions_variables": "write", "metadata": "read"});
    let server = server_with(vec![
        json!({"kind": "app", "id": NARROW_APP_ID, "slug": "variables-narrow",
               "owner": fixture::ORG, "public_key": fixture::APP_PUBLIC_KEY,
               "permissions": permissions, "events": []}),
        json!({"kind": "installation", "id": NARROW_INSTALLATION_ID, "app": "variables-narrow",
               "account": fixture::ORG, "repositories": [fixture::PRIVATE_REPO],
               "permissions": permissions}),
    ])
    .await;
    created(
        &writer(&server),
        ORG_VARIABLES,
        &json!({"name": "shared", "value": "1", "visibility": "selected"}),
    )
    .await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: USER_TOKEN.to_owned(),
                kind: TokenKind::User,
                app_id: Some(NARROW_APP_ID),
                installation_id: None,
                user_id: Some(fixture::ALICE_ID),
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: true,
                created_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap();
    let client = GoGithub::new(&server).with_token(USER_TOKEN);
    let path = |id: i64| format!("{ORG_VARIABLES}/shared/repositories/{id}");

    // When the token adds the public repository its App is not installed on, then the private one
    let public = send(
        &client,
        Method::PUT,
        &path(fixture::PUBLIC_REPO_ID),
        &json!(null),
    )
    .await;
    let private = send(
        &client,
        Method::PUT,
        &path(fixture::PRIVATE_REPO_ID),
        &json!(null),
    )
    .await;

    // Then only the private one is added, as a user token reaches what both the user and the
    // App reach
    assert_eq!(public.status, StatusCode::NOT_FOUND);
    assert_eq!(private.status, StatusCode::NO_CONTENT);
    assert_eq!(
        selected(&writer(&server), "shared").await,
        [fixture::PRIVATE_REPO_ID]
    );
}

#[tokio::test]
async fn a_public_repo_token_writes_the_variables_of_a_public_repository_only() {
    // Given alice's classic token that holds public_repo alone
    let server = server().await;
    let client = personal(&server, PUBLIC_ONLY, fixture::ALICE_ID, &["public_repo"]);
    let body = json!({"name": "MODE", "value": "1"});

    // When it creates a variable of the public and of the private repository
    let public = send(&client, Method::POST, VARIABLES, &body).await;
    let private = send(&client, Method::POST, PRIVATE_VARIABLES, &body).await;

    // Then the public write is done, as the plan lets public_repo write a public repository,
    // and the private repository stays hidden
    assert_eq!(public.status, StatusCode::CREATED);
    assert_eq!(private.status, StatusCode::NOT_FOUND);
    assert_eq!(
        client.get(&format!("{VARIABLES}/MODE")).await.json()["value"],
        "1"
    );
}

#[tokio::test]
async fn an_empty_selection_beside_another_visibility_selects_nothing() {
    // Given an organization variable for selected repositories
    let server = server().await;
    let client = writer(&server);
    created(
        &client,
        ORG_VARIABLES,
        &json!({"name": "shared", "value": "1", "visibility": "selected",
                "selected_repository_ids": [fixture::PUBLIC_REPO_ID]}),
    )
    .await;

    // When it becomes visible to all with an empty list beside, as the shared RepoAccess
    // contract of the model crate answers it
    no_content(
        &client,
        Method::PATCH,
        &format!("{ORG_VARIABLES}/shared"),
        &json!({"visibility": "all", "selected_repository_ids": []}),
    )
    .await;

    // Then it reaches every repository
    let read = client.get(&format!("{ORG_VARIABLES}/shared")).await.json();
    assert_eq!(read["visibility"], "all");
    assert_eq!(org_names(&client, "private").await, ["SHARED"]);
}

#[tokio::test]
async fn only_the_owner_writes_the_environment_variables_of_a_personal_repository() {
    // Given alice's repository with an environment, and bob as a collaborator with admin
    let server = start(vec![
        json!({"kind": "repository", "owner": fixture::ALICE, "name": "demo",
               "collaborators": [{"login": fixture::BOB, "permission": "admin"}]}),
        json!({"kind": "environment", "repository": "alice/demo", "name": "prod"}),
    ])
    .await;
    let path = "repos/alice/demo/environments/prod/variables";
    let body = json!({"name": "MODE", "value": "1"});

    // When bob and then alice create a variable of the environment
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let refused = send(&bob, Method::POST, path, &body).await;

    // Then only the owner's is created, as the guide asks the owner of a personal repository
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    created(&alice(&server), path, &body).await;
}

#[tokio::test]
async fn clearing_a_selection_forgets_a_repository_that_left_the_organization() {
    // Given an organization variable that selects acme/public
    let server = server().await;
    let client = writer(&server);
    created(
        &client,
        ORG_VARIABLES,
        &json!({"name": "shared", "value": "1", "visibility": "selected",
                "selected_repository_ids": [fixture::PUBLIC_REPO_ID]}),
    )
    .await;
    let move_to = |owner: i64| {
        server
            .server
            .services()
            .store
            .update(|tx| {
                let mut repo =
                    (**tx.table::<Repos>().get(fixture::PUBLIC_REPO_ID).unwrap()).clone();
                repo.owner_id = owner;
                tx.table_mut::<Repos>().replace(repo)?;
                Ok(())
            })
            .unwrap();
    };

    // When acme/public leaves acme, the selection is cleared, and the repository comes back
    move_to(fixture::BOB_ID);
    no_content(
        &client,
        Method::PUT,
        &format!("{ORG_VARIABLES}/shared/repositories"),
        &json!({"selected_repository_ids": []}),
    )
    .await;
    move_to(fixture::ORG_ID);

    // Then the cleared selection stays empty
    assert_eq!(selected(&client, "shared").await, Vec::<i64>::new());
}

#[tokio::test]
async fn an_empty_variable_list_links_no_page() {
    // Given a repository without variables
    let server = server().await;

    // When its second page is read with one variable a page
    let answer = writer(&server)
        .get(&format!("{VARIABLES}?page=2&per_page=1"))
        .await;

    // Then it answers an empty list without Link, as live
    // `repos/bartsmykla/hubdouble/actions/variables?page=2&per_page=1` did on 2026-12-03
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.json(), json!({"total_count": 0, "variables": []}));
    assert_eq!(answer.header("link"), "");
}

#[tokio::test]
async fn an_environment_holds_one_hundred_variables_and_refuses_a_null_value() {
    // Given an environment with 99 seeded variables
    let extra = (0..99)
        .map(|i| {
            json!({"kind": "actions_variable", "repository": "acme/public",
                   "environment": "stage/one", "name": format!("V{i:02}"), "value": "x"})
        })
        .collect();
    let server = server_with(extra).await;
    let client = writer(&server);

    // When the 100th and the 101st are created
    created(&client, STAGE, &json!({"name": "HUNDREDTH", "value": "x"})).await;
    let over = send(
        &client,
        Method::POST,
        STAGE,
        &json!({"name": "OVER", "value": "x"}),
    )
    .await;

    // Then the documented limit of 100 refuses the 101st
    assert_eq!(over.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(client.get(STAGE).await.json()["total_count"], 100);

    // When a variable of the environment is updated with a null value
    let null = send(
        &client,
        Method::PATCH,
        &format!("{STAGE}/V00"),
        &json!({"value": null}),
    )
    .await;

    // Then it is refused and the value stays
    assert_eq!(null.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        client.get(&format!("{STAGE}/V00")).await.json()["value"],
        "x"
    );
}
