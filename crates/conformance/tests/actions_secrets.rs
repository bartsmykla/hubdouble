#![expect(
    clippy::unwrap_used,
    reason = "tests fail immediately when an answer and its contract differ"
)]

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use crypto_box::PublicKey;
use http::{Method, StatusCode};
use hubdouble_model::{Access, Timestamp, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use serde_json::{Value, json};

const SECRETS: &str = "repos/acme/public/actions/secrets";
const STAGE: &str = "repos/acme/public/environments/stage%2Fone/secrets";
const ORG_SECRETS: &str = "orgs/acme/actions/secrets";
const APP_ID: i64 = 4020;
const INSTALLATION_ID: i64 = 5020;
const WRITER: &str = "ghs_secrets_writer";
const METADATA: &str = "ghs_secrets_metadata_only";

async fn server() -> TestServer {
    let permissions = json!({"secrets": "write", "environments": "write",
        "organization_secrets": "write", "actions_variables": "write", "metadata": "read"});
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for entry in fixture::seed().into_iter().chain([
        json!({"kind": "app", "id": APP_ID, "slug": "secrets", "owner": fixture::ORG,
               "public_key": fixture::APP_PUBLIC_KEY, "permissions": permissions, "events": []}),
        json!({"kind": "installation", "id": INSTALLATION_ID, "app": "secrets",
               "account": fixture::ORG, "repository_selection": "all", "permissions": permissions}),
        json!({"kind": "environment", "repository": "acme/public", "name": "stage/one"}),
        json!({"kind": "environment", "repository": "acme/private", "name": "stage/one"}),
    ]) {
        builder = builder.entry(entry);
    }
    let server = builder.start().await;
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

fn writer(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(WRITER)
}

struct Key {
    key_id: String,
    key: PublicKey,
}

async fn public_key(client: &GoGithub, list: &str) -> Key {
    let answer = client.get(&format!("{list}/public-key")).await;
    assert_eq!(answer.status, StatusCode::OK, "{list}");
    let body = answer.json();
    let bytes: [u8; 32] = STANDARD
        .decode(body["key"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    Key {
        key_id: body["key_id"].as_str().unwrap().to_owned(),
        key: PublicKey::from(bytes),
    }
}

fn sealed(key: &Key, value: &[u8]) -> Value {
    let sealed = key.key.seal(&mut StdRng::seed_from_u64(7), value).unwrap();
    json!({"encrypted_value": STANDARD.encode(sealed), "key_id": key.key_id})
}

fn with(mut body: Value, extra: &Value) -> Value {
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    body
}

async fn put(client: &GoGithub, path: &str, body: &Value) -> Answer {
    client.call_json(Method::PUT, path, body).await
}

fn names(list: &Value) -> Vec<&str> {
    list["secrets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_repository_secret_is_created_with_201_updated_with_204_and_never_answers_a_value() {
    // Given the public key of acme/public
    let server = server().await;
    let client = writer(&server);
    let key = public_key(&client, SECRETS).await;
    assert_eq!(key.key_id.len(), 18);

    // When a secret is sent in lower case
    let created = put(&client, &format!("{SECRETS}/token"), &sealed(&key, b"one")).await;

    // Then it answers 201 with an empty object, and reads back by name in any case with
    // metadata only
    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(created.json(), json!({}));
    let read = client.get(&format!("{SECRETS}/Token")).await;
    assert_eq!(read.status, StatusCode::OK);
    let read = read.json();
    let mut fields: Vec<&str> = read
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(fields, ["created_at", "name", "updated_at"]);
    assert_eq!(read["name"], "TOKEN");

    // When it is sent again a minute later in another case
    server.clock.advance(60);
    let updated = put(&client, &format!("{SECRETS}/TOKEN"), &sealed(&key, b"two")).await;

    // Then it answers 204, keeps its creation time and takes a new update time
    assert_eq!(updated.status, StatusCode::NO_CONTENT);
    assert!(updated.body.is_empty());
    let listed = client.get(SECRETS).await.json();
    assert_eq!(listed["total_count"], 1);
    assert_eq!(listed["secrets"][0]["created_at"], read["created_at"]);
    assert_ne!(listed["secrets"][0]["updated_at"], read["updated_at"]);
    assert!(listed["secrets"][0].get("value").is_none());

    // When it is deleted twice
    let first = client
        .call(Method::DELETE, &format!("{SECRETS}/token"))
        .await;
    let second = client
        .call(Method::DELETE, &format!("{SECRETS}/token"))
        .await;

    // Then the first answers 204 and the second finds nothing
    assert_eq!(first.status, StatusCode::NO_CONTENT);
    assert_eq!(second.status, StatusCode::NOT_FOUND);
    assert_eq!(client.get(SECRETS).await.json()["total_count"], 0);
}

#[tokio::test]
async fn a_secret_write_refuses_another_key_a_value_that_is_not_base64_and_a_bad_name() {
    // Given the keys of acme/public and of its environment
    let server = server().await;
    let client = writer(&server);
    let key = public_key(&client, SECRETS).await;
    let other = public_key(&client, STAGE).await;
    let good = sealed(&key, b"value");

    for body in [
        // When the box is sealed to another key, or names the other key's ID
        sealed(&other, b"value"),
        with(good.clone(), &json!({"key_id": other.key_id})),
        // or the value is not base64, or a field is missing or null
        with(good.clone(), &json!({"encrypted_value": "not base64!"})),
        json!({"key_id": key.key_id}),
        json!({"encrypted_value": good["encrypted_value"]}),
        with(good.clone(), &json!({"key_id": null})),
    ] {
        let answer = put(&client, &format!("{SECRETS}/NAME"), &body).await;

        // Then it answers 422
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    // When a value that is not base64 is sent
    let sent = "plain text sent by mistake";
    let echoed = put(
        &client,
        &format!("{SECRETS}/NAME"),
        &with(good.clone(), &json!({"encrypted_value": sent})),
    )
    .await;

    // Then the answer does not hold it, and has no errors, as the live answer that
    // rollthecloudinc/hedge issue 276 quotes has none
    assert_eq!(echoed.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!String::from_utf8_lossy(&echoed.body).contains(sent));
    assert!(echoed.json().get("errors").is_none());

    // When a number is sent as the value
    let number = put(
        &client,
        &format!("{SECRETS}/NAME"),
        &with(good.clone(), &json!({"encrypted_value": 731_942})),
    )
    .await;

    // Then the answer does not hold it either
    assert_eq!(number.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!String::from_utf8_lossy(&number.body).contains("731942"));

    // When names that GitHub forbids are sent with a good box
    for name in ["A-B", "GITHUB_TOKEN", "github_x", "1ST"] {
        let answer = put(&client, &format!("{SECRETS}/{name}"), &good).await;

        // Then each is refused
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
    }

    // And nothing was stored
    assert_eq!(client.get(SECRETS).await.json()["total_count"], 0);
}

#[tokio::test]
async fn an_environment_has_its_own_key_and_secrets_and_takes_the_by_id_path_of_gh() {
    // Given acme/public, its environment stage/one, and the environment's key
    let server = server().await;
    let client = writer(&server);
    let repo_key = public_key(&client, SECRETS).await;
    let key = public_key(&client, STAGE).await;
    assert_ne!(key.key_id, repo_key.key_id);

    // When a box sealed to the repository key is sent to the environment
    let refused = put(
        &client,
        &format!("{STAGE}/DEPLOY"),
        &sealed(&repo_key, b"x"),
    )
    .await;

    // Then it is refused
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);

    // When a secret is written to the environment, named in another case, as gh secret set
    // --env does
    let created = put(
        &client,
        "repos/acme/public/environments/STAGE%2FONE/secrets/deploy",
        &sealed(&key, b"x"),
    )
    .await;

    // Then it belongs to the environment and not to the repository
    assert_eq!(created.status, StatusCode::CREATED);
    let listed = client.get(STAGE).await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(names(&listed.json()), ["DEPLOY"]);
    assert_eq!(
        client.get(&format!("{STAGE}/deploy")).await.json()["name"],
        "DEPLOY"
    );
    assert_eq!(client.get(SECRETS).await.json()["total_count"], 0);

    // When the environment's key, its secrets and its variables are reached by repository ID,
    // as gh variable set --env calls them
    let by_id = format!(
        "repositories/{}/environments/stage%2Fone",
        fixture::PUBLIC_REPO_ID
    );
    let id_key = client.get(&format!("{by_id}/secrets/public-key")).await;
    let id_secret = client.get(&format!("{by_id}/secrets/DEPLOY")).await;
    let id_variable = client
        .call_json(
            Method::POST,
            &format!("{by_id}/variables"),
            &json!({"name": "TARGET", "value": "eu"}),
        )
        .await;

    // Then they answer as through the owner and name
    assert_eq!(id_key.json()["key_id"], key.key_id.as_str());
    assert_eq!(id_secret.json()["name"], "DEPLOY");
    assert_eq!(id_variable.status, StatusCode::CREATED);
    let variable = client
        .get("repos/acme/public/environments/stage%2Fone/variables/TARGET")
        .await;
    assert_eq!(variable.json()["value"], "eu");

    // When an environment that does not exist is named
    let missing = "repos/acme/public/environments/missing/secrets";
    for (method, path) in [
        (Method::GET, missing.to_owned()),
        (Method::GET, format!("{missing}/public-key")),
        (Method::GET, format!("{missing}/DEPLOY")),
        (Method::DELETE, format!("{missing}/DEPLOY")),
    ] {
        // Then it answers 404
        assert_eq!(
            client.call(method.clone(), &path).await.status,
            StatusCode::NOT_FOUND,
            "{method} {path}"
        );
    }
    let missing_put = put(&client, &format!("{missing}/DEPLOY"), &sealed(&key, b"x")).await;
    assert_eq!(missing_put.status, StatusCode::NOT_FOUND);

    // When the secret is deleted
    let deleted = client
        .call(Method::DELETE, &format!("{STAGE}/DEPLOY"))
        .await;

    // Then the environment holds none
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(client.get(STAGE).await.json()["total_count"], 0);
}

#[tokio::test]
async fn an_environment_made_again_has_a_new_key_and_none_of_the_old_secrets() {
    // Given a secret of the environment stage/one
    let server = server().await;
    let client = writer(&server);
    let old = public_key(&client, STAGE).await;
    let body = sealed(&old, b"x");
    assert_eq!(
        put(&client, &format!("{STAGE}/DEPLOY"), &body).await.status,
        StatusCode::CREATED
    );

    // When the environment is deleted and made again with the same name
    let deleted = server
        .admin(Method::DELETE, "environments/acme/public/stage%2Fone", None)
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let entry = json!({"repository": "acme/public", "name": "stage/one"});
    assert_eq!(
        server
            .admin(Method::POST, "environment", Some(&entry))
            .await
            .status,
        StatusCode::CREATED
    );

    // Then it holds no secret, has another key, and refuses a box sealed to the old one
    assert_eq!(client.get(STAGE).await.json()["total_count"], 0);
    let new = public_key(&client, STAGE).await;
    assert_ne!(new.key_id, old.key_id);
    assert_eq!(
        put(&client, &format!("{STAGE}/DEPLOY"), &body).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

async fn selected(client: &GoGithub, name: &str) -> Vec<i64> {
    let answer = client
        .get(&format!("{ORG_SECRETS}/{name}/repositories"))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    answer.json()["repositories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect()
}

#[tokio::test]
async fn an_organization_secret_needs_a_visibility_and_selects_repositories_only_with_selected() {
    // Given the organization's key
    let server = server().await;
    let client = writer(&server);
    let key = public_key(&client, ORG_SECRETS).await;
    let path = format!("{ORG_SECRETS}/SHARED");

    // When a secret is sent without a visibility, or with repositories beside private
    let without = put(&client, &path, &sealed(&key, b"x")).await;
    let private = put(
        &client,
        &path,
        &with(
            sealed(&key, b"x"),
            &json!({"visibility": "private", "selected_repository_ids": [fixture::PUBLIC_REPO_ID]}),
        ),
    )
    .await;

    // Then both are refused
    assert_eq!(without.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(private.status, StatusCode::UNPROCESSABLE_ENTITY);

    // When it is sent with selected and acme/public
    let created = put(
        &client,
        &path,
        &with(
            sealed(&key, b"x"),
            &json!({"visibility": "selected", "selected_repository_ids": [fixture::PUBLIC_REPO_ID]}),
        ),
    )
    .await;

    // Then it answers 201 and names its selection
    assert_eq!(created.status, StatusCode::CREATED);
    let read = client.get(&path).await.json();
    assert_eq!(read["visibility"], "selected");
    assert!(
        read["selected_repositories_url"]
            .as_str()
            .unwrap()
            .ends_with("/orgs/acme/actions/secrets/SHARED/repositories")
    );
    assert!(read.get("value").is_none());
    assert_eq!(selected(&client, "SHARED").await, [fixture::PUBLIC_REPO_ID]);
    let seen = client
        .get("repos/acme/public/actions/organization-secrets")
        .await
        .json();
    assert_eq!(names(&seen), ["SHARED"]);
    let unseen = client
        .get("repos/acme/private/actions/organization-secrets")
        .await
        .json();
    assert_eq!(unseen["total_count"], 0);

    // When repositories are added, set and removed
    let add = format!("{path}/repositories/{}", fixture::PRIVATE_REPO_ID);
    assert_eq!(
        client.call(Method::PUT, &add).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        selected(&client, "SHARED").await,
        [fixture::PUBLIC_REPO_ID, fixture::PRIVATE_REPO_ID]
    );
    let set = client
        .call_json(
            Method::PUT,
            &format!("{path}/repositories"),
            &json!({"selected_repository_ids": [fixture::PRIVATE_REPO_ID]}),
        )
        .await;
    assert_eq!(set.status, StatusCode::NO_CONTENT);
    assert_eq!(
        selected(&client, "SHARED").await,
        [fixture::PRIVATE_REPO_ID]
    );
    assert_eq!(
        client.call(Method::DELETE, &add).await.status,
        StatusCode::NO_CONTENT
    );

    // Then the selection follows each change
    assert_eq!(selected(&client, "SHARED").await, Vec::<i64>::new());

    // When it is deleted
    let deleted = client.call(Method::DELETE, &path).await;

    // Then the organization holds none
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(client.get(ORG_SECRETS).await.json()["total_count"], 0);
}

#[tokio::test]
async fn an_organization_secret_sent_again_with_all_drops_its_selection() {
    // Given an organization secret that selects acme/public
    let server = server().await;
    let client = writer(&server);
    let key = public_key(&client, ORG_SECRETS).await;
    let path = format!("{ORG_SECRETS}/SHARED");
    let selecting = with(
        sealed(&key, b"x"),
        &json!({"visibility": "selected", "selected_repository_ids": [fixture::PUBLIC_REPO_ID]}),
    );
    assert_eq!(
        put(&client, &path, &selecting).await.status,
        StatusCode::CREATED
    );

    // When it is sent again with all
    let all = put(
        &client,
        &path,
        &with(sealed(&key, b"y"), &json!({"visibility": "all"})),
    )
    .await;

    // Then it answers 204 and lists without a selection URL
    assert_eq!(all.status, StatusCode::NO_CONTENT);
    let listed = client.get(ORG_SECRETS).await.json();
    assert_eq!(listed["secrets"][0]["visibility"], "all");
    assert!(
        listed["secrets"][0]
            .get("selected_repositories_url")
            .is_none()
    );

    // When its selection is listed and replaced, and one repository is added and removed
    let replaced = client
        .call_json(
            Method::PUT,
            &format!("{path}/repositories"),
            &json!({"selected_repository_ids": [fixture::PUBLIC_REPO_ID]}),
        )
        .await;
    let one = format!("{path}/repositories/{}", fixture::PUBLIC_REPO_ID);
    let added = client.call(Method::PUT, &one).await;
    let removed = client.call(Method::DELETE, &one).await;

    // Then the list holds none, and the replacement answers 409 as live GitHub did for
    // gh secret set --clear-repos (cli/cli pull request 10613), as do the documented add and
    // remove
    assert_eq!(selected(&client, "SHARED").await, Vec::<i64>::new());
    assert_eq!(replaced.status, StatusCode::CONFLICT);
    assert_eq!(added.status, StatusCode::CONFLICT);
    assert_eq!(removed.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn an_organization_secret_sent_again_as_selected_without_ids_selects_none() {
    // Given an organization secret that selects acme/public
    let server = server().await;
    let client = writer(&server);
    let key = public_key(&client, ORG_SECRETS).await;
    let path = format!("{ORG_SECRETS}/SHARED");
    let selecting = with(
        sealed(&key, b"x"),
        &json!({"visibility": "selected", "selected_repository_ids": [fixture::PUBLIC_REPO_ID]}),
    );
    assert_eq!(
        put(&client, &path, &selecting).await.status,
        StatusCode::CREATED
    );

    // When it is sent again as selected without selected_repository_ids, as
    // gh secret set --no-repos-selected sends it
    let again = put(
        &client,
        &path,
        &with(sealed(&key, b"y"), &json!({"visibility": "selected"})),
    )
    .await;

    // Then it selects no repository, as live GitHub answered that command (cli/cli pull
    // request 11217)
    assert_eq!(again.status, StatusCode::NO_CONTENT);
    assert_eq!(selected(&client, "SHARED").await, Vec::<i64>::new());
}

#[tokio::test]
async fn a_secret_body_that_is_no_object_is_refused_without_repeating_it() {
    // Given the key of acme/public
    let server = server().await;
    let client = writer(&server);
    let _key = public_key(&client, SECRETS).await;

    // When the whole body is a JSON string
    let sent = "plain text body sent by mistake";
    let answer = put(&client, &format!("{SECRETS}/NAME"), &json!(sent)).await;

    // Then it answers 422 without the string
    assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!String::from_utf8_lossy(&answer.body).contains(sent));
}

#[tokio::test]
async fn secret_lists_page_by_thirty_and_at_most_one_hundred() {
    // Given 101 secrets of acme/public, of its environment and of the organization
    let server = server().await;
    for i in 0..101 {
        let name = format!("S{i:03}");
        for entry in [
            json!({"repository": "acme/public", "name": name}),
            json!({"repository": "acme/public", "environment": "stage/one", "name": name}),
            json!({"organization": "acme", "name": name, "visibility": "all"}),
        ] {
            assert_eq!(
                server
                    .admin(Method::POST, "actions_secret", Some(&entry))
                    .await
                    .status,
                StatusCode::CREATED
            );
        }
    }
    let client = writer(&server);

    for path in [SECRETS, STAGE, ORG_SECRETS] {
        // When each list is read without per_page, and with per_page 100
        let first = client.get(path).await;
        let most = client.get(&format!("{path}?per_page=100")).await;

        // Then the first holds 30 sorted by name, and the second 100
        let body = first.json();
        assert_eq!(body["total_count"], 101);
        assert_eq!(
            names(&body),
            (0..30).map(|i| format!("S{i:03}")).collect::<Vec<_>>()
        );
        assert!(
            first.header("link").contains("page=4>; rel=\"last\""),
            "{path}"
        );
        assert_eq!(most.json()["secrets"].as_array().unwrap().len(), 100);
    }
}

#[tokio::test]
async fn a_repository_holds_at_most_one_hundred_secrets_and_an_update_still_passes() {
    // Given 100 secrets of acme/public
    let server = server().await;
    for i in 0..100 {
        let entry = json!({"repository": "acme/public", "name": format!("S{i:03}")});
        server
            .admin(Method::POST, "actions_secret", Some(&entry))
            .await;
    }
    let client = writer(&server);
    let key = public_key(&client, SECRETS).await;

    // When one more is sent, and one that exists
    let more = put(&client, &format!("{SECRETS}/EXTRA"), &sealed(&key, b"x")).await;
    let again = put(&client, &format!("{SECRETS}/S000"), &sealed(&key, b"x")).await;

    // Then the new one is refused and the existing one is updated
    assert_eq!(more.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(again.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_value_above_48_kb_is_refused() {
    // Given the key of acme/public
    let server = server().await;
    let client = writer(&server);
    let key = public_key(&client, SECRETS).await;

    // When a value of 48 KB and one byte more are sent
    let most = put(
        &client,
        &format!("{SECRETS}/MOST"),
        &sealed(&key, &vec![b'x'; 48 * 1024]),
    )
    .await;
    let over = put(
        &client,
        &format!("{SECRETS}/OVER"),
        &sealed(&key, &vec![b'x'; 48 * 1024 + 1]),
    )
    .await;

    // Then only the first is kept
    assert_eq!(most.status, StatusCode::CREATED);
    assert_eq!(over.status, StatusCode::UNPROCESSABLE_ENTITY);

    // When a base64 string of a megabyte is sent
    let huge = put(
        &client,
        &format!("{SECRETS}/HUGE"),
        &json!({"encrypted_value": "A".repeat(1 << 20), "key_id": key.key_id}),
    )
    .await;

    // Then it is refused as too large
    assert_eq!(huge.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(huge.json()["errors"][0]["field"], "encrypted_value");
}

fn routes(keys: &BTreeMap<&str, Key>) -> Vec<(Method, String, Value)> {
    let none = json!(null);
    let repo = sealed(&keys[SECRETS], b"x");
    let stage = sealed(&keys[STAGE], b"x");
    let org = with(
        sealed(&keys[ORG_SECRETS], b"x"),
        &json!({"visibility": "selected", "selected_repository_ids": [fixture::PUBLIC_REPO_ID]}),
    );
    let seeded = format!("{ORG_SECRETS}/SEEDED");
    let one = format!("{seeded}/repositories/{}", fixture::PUBLIC_REPO_ID);
    vec![
        (Method::GET, format!("{SECRETS}/public-key"), none.clone()),
        (Method::PUT, format!("{SECRETS}/NEW"), repo),
        (Method::DELETE, format!("{SECRETS}/SEEDED"), none.clone()),
        (Method::GET, format!("{STAGE}/public-key"), none.clone()),
        (Method::GET, STAGE.to_owned(), none.clone()),
        (Method::GET, format!("{STAGE}/SEEDED"), none.clone()),
        (Method::PUT, format!("{STAGE}/NEW"), stage),
        (Method::DELETE, format!("{STAGE}/SEEDED"), none.clone()),
        (
            Method::GET,
            format!("{ORG_SECRETS}/public-key"),
            none.clone(),
        ),
        (Method::GET, ORG_SECRETS.to_owned(), none.clone()),
        (Method::GET, seeded.clone(), none.clone()),
        (Method::PUT, format!("{ORG_SECRETS}/NEW"), org),
        (Method::GET, format!("{seeded}/repositories"), none.clone()),
        (
            Method::PUT,
            format!("{seeded}/repositories"),
            json!({"selected_repository_ids": [fixture::PUBLIC_REPO_ID]}),
        ),
        (Method::DELETE, one.clone(), none.clone()),
        (Method::PUT, one, none.clone()),
        (Method::DELETE, seeded, none),
    ]
}

#[tokio::test]
async fn every_secret_route_needs_its_permission_and_hides_an_unseen_repository() {
    // Given a seeded secret in each scope, and the keys of each scope
    let server = server().await;
    for entry in [
        json!({"repository": "acme/public", "name": "seeded"}),
        json!({"repository": "acme/public", "environment": "stage/one", "name": "seeded"}),
        json!({"organization": "acme", "name": "seeded",
               "visibility": "selected", "repositories": ["acme/public"]}),
    ] {
        assert_eq!(
            server
                .admin(Method::POST, "actions_secret", Some(&entry))
                .await
                .status,
            StatusCode::CREATED
        );
    }
    let client = writer(&server);
    let mut keys = BTreeMap::new();
    for list in [SECRETS, STAGE, ORG_SECRETS] {
        keys.insert(list, public_key(&client, list).await);
    }
    let metadata = GoGithub::new(&server).with_token(METADATA);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);

    for (method, path, body) in routes(&keys) {
        // When a token without the route's permission calls it
        let denied = metadata.call_json(method.clone(), &path, &body).await;

        // Then it answers 403 and names the permission
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_ne!(denied.header("x-accepted-github-permissions"), "");

        if path.starts_with("repos/") {
            // When bob, who cannot see acme/private, names it
            let hidden = path.replacen("acme/public", "acme/private", 1);
            let answer = bob.call_json(method.clone(), &hidden, &body).await;

            // Then it answers 404
            assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method} {hidden}");
        } else {
            // Then bob, a member who is no owner, gets 403 for the organization's secrets
            let answer = bob.call_json(method.clone(), &path, &body).await;
            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method} {path}");
        }
    }

    // When the writer calls each route in turn
    for (method, path, body) in routes(&keys) {
        let answer = client.call_json(method.clone(), &path, &body).await;

        // Then each succeeds
        assert!(
            answer.status.is_success(),
            "{method} {path} {}",
            answer.status
        );
    }
}

#[tokio::test]
async fn a_public_repo_token_writes_the_secrets_of_a_public_repository_only() {
    // Given alice, an owner of acme, with a classic token that holds public_repo only
    let server = server().await;
    let token = "ghp_secrets_alice_public_repo_0000000000";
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
                user_id: Some(fixture::ALICE_ID),
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: vec!["public_repo".to_owned()],
                expires_at: None,
                revoked: false,
                owner_seeded: true,
                created_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap();
    let client = GoGithub::new(&server).with_token(token);
    let writer = writer(&server);
    let key = public_key(&writer, SECRETS).await;
    let stage = public_key(&writer, STAGE).await;

    // When it writes a secret of acme/public, of its environment, and of acme/private
    let repo = put(&client, &format!("{SECRETS}/ONE"), &sealed(&key, b"x")).await;
    let environment = put(&client, &format!("{STAGE}/ONE"), &sealed(&stage, b"x")).await;
    let private = put(
        &client,
        "repos/acme/private/actions/secrets/ONE",
        &sealed(&key, b"x"),
    )
    .await;

    // Then the public repository takes both, as a write to a public repository needs
    // public_repo, and the private repository is hidden
    assert_eq!(repo.status, StatusCode::CREATED);
    assert_eq!(environment.status, StatusCode::CREATED);
    assert_eq!(private.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_reader_takes_the_repository_key_and_only_an_admin_the_environment_key() {
    // Given carol, who reads acme/private, and alice, an owner of acme
    let server = server().await;
    let carol = GoGithub::new(&server).with_token(fixture::CAROL_TOKEN);
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);

    // When each reads the key of the repository and of its environment
    let repo = "repos/acme/private/actions/secrets/public-key";
    let environment = "repos/acme/private/environments/stage%2Fone/secrets/public-key";

    // Then carol reads only the repository key, and alice both
    assert_eq!(carol.get(repo).await.status, StatusCode::OK);
    assert_eq!(carol.get(environment).await.status, StatusCode::FORBIDDEN);
    assert_eq!(alice.get(repo).await.status, StatusCode::OK);
    assert_eq!(alice.get(environment).await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_caller_without_a_role_gets_404_under_a_missing_environment_and_403_under_one() {
    // Given carol, who has no role on acme/public, which has the environment stage/one
    let server = server().await;
    let carol = GoGithub::new(&server).with_token(fixture::CAROL_TOKEN);
    let suffixes = [
        "secrets",
        "secrets/public-key",
        "secrets/DEPLOY",
        "variables",
        "variables/MODE",
    ];

    // When carol reads the secrets and variables of a missing environment and of stage/one
    let mut missing = Vec::new();
    let mut existing = Vec::new();
    for suffix in suffixes {
        let base = "repos/acme/public/environments";
        missing.push(carol.get(&format!("{base}/missing/{suffix}")).await.status);
        existing.push(
            carol
                .get(&format!("{base}/stage%2Fone/{suffix}"))
                .await
                .status,
        );
    }

    // Then the missing environment answers 404 and the existing one 403, as live cli/cli
    // answered a caller without a role there (2026-12-06)
    assert_eq!(missing, [StatusCode::NOT_FOUND; 5]);
    assert_eq!(existing, [StatusCode::FORBIDDEN; 5]);
}

#[tokio::test]
async fn a_token_without_the_scope_keeps_its_403_under_a_missing_environment() {
    // Given carol, who has no role on acme/public, with a classic token that holds only gist
    let server = server().await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: "ghp_carol_with_gist_only".to_owned(),
                kind: TokenKind::Personal,
                app_id: None,
                installation_id: None,
                user_id: Some(fixture::CAROL_ID),
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: vec!["gist".to_owned()],
                expires_at: None,
                revoked: false,
                owner_seeded: true,
                created_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap();
    let carol = GoGithub::new(&server).with_token("ghp_carol_with_gist_only");

    // When she writes a secret of a missing environment
    let refused = carol
        .call_json(
            Method::PUT,
            "repos/acme/public/environments/missing/secrets/DEPLOY",
            &json!({"encrypted_value": "x", "key_id": "1"}),
        )
        .await;

    // Then the scope refusal stays a 403 that names the scopes, as the live reads that
    // answered 404 under a missing environment came from a token that held them
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{:?}", refused.body);
    assert!(
        !refused.header("x-accepted-oauth-scopes").is_empty(),
        "{:?}",
        refused.body
    );
}
