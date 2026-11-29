use std::collections::BTreeMap;

use http::header::ACCEPT;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use hubdouble_model::{Timestamp, Token, TokenKind};
use hubdouble_store::{Accounts, Tokens};
use hubdouble_testkit::fixture::{self, ALICE_TOKEN, PUBLIC_REPO_ID};
use hubdouble_testkit::{Answer, GoGithub, Graphql, TestServer};
use serde_json::{Value, json};

const ALICE_OAUTH_TOKEN: &str = "gho_alice_without_sso";
const HOOK_READ_TOKEN: &str = "ghp_alice_hook_read_only";
const APP_JWT: &str = concat!(
    "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOjQwMDEsImlhdCI6MTc2NzIyNTU0MCwiZXhwIjoxNzY3MjI2MjAwfQ.",
    "Fb_Cv3LZFiOrzUD6Lno5Qf6-AANwusj3b1QaF1VaRQfOYIsKZGViN0GQFeGjdguShxI5K_LMgk1PIrCPCOSXqcP6-606bfAyxfZ4",
    "Fy4ud8oR6GLiB3fpnGL4Nek6rVcnFA-WgRgjJzEIocsWRjfeZysfk2Wk3xo4kd2-cy5p7KJIiTYxl9EGWz91jd-_rsRJ1ChtmRZx",
    "7D7uE6bxtphwoO8NfojSuCue9yrK1tyUwQFCeTH0FafdsF-TsWjQeC15nOdrhGU-QU9eYHge0Cd5v7Pke48VZcefC27B812TTExpB",
    "RAAlwwQvlUrAxc_ss-RjTXEqvhU2UZCKyYLpreDhA"
);

const FOLLOW_REDIRECTS: &str =
    "https://docs.github.com/rest/guides/best-practices-for-using-the-rest-api#follow-redirects";

async fn server() -> TestServer {
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for entry in fixture::seed() {
        builder = builder.entry(entry);
    }
    builder.start().await
}

async fn admin(server: &TestServer, method: Method, path: &str, body: Option<&Value>) {
    let answer = server.admin(method, path, body).await;
    assert!(
        answer.status.is_success(),
        "{path}: {} {}",
        answer.status,
        String::from_utf8_lossy(&answer.body)
    );
}

fn assert_redirect(answer: &Answer, status: StatusCode, location: &str) {
    assert_eq!(answer.status, status);
    assert_eq!(answer.header("location"), location);
    let body = answer.json();
    assert_eq!(body["url"], location);
    assert_eq!(body["documentation_url"], FOLLOW_REDIRECTS);
}

#[tokio::test]
async fn an_old_name_redirects_reads_and_writes_to_the_repository_id() {
    let server = server().await;
    let client = GoGithub::new(&server).with_token(ALICE_TOKEN);
    let by_id = format!("{}repositories/{PUBLIC_REPO_ID}", client.base());

    // Given
    admin(
        &server,
        Method::PATCH,
        "repos/acme/public",
        Some(&json!({"name": "shiny"})),
    )
    .await;

    // When
    let read = client.get("repos/acme/public").await;
    let listed = client.get("repos/ACME/Public/issues?state=all").await;
    let written = client
        .post("repos/acme/public/issues", &json!({"title": "Lost"}))
        .await;

    // Then
    assert_redirect(&read, StatusCode::MOVED_PERMANENTLY, &by_id);
    assert_eq!(read.json()["message"], "Moved Permanently");
    assert_redirect(
        &listed,
        StatusCode::MOVED_PERMANENTLY,
        &format!("{by_id}/issues?state=all"),
    );
    assert_redirect(
        &written,
        StatusCode::TEMPORARY_REDIRECT,
        &format!("{by_id}/issues"),
    );
    let followed = client
        .get(&format!("repositories/{PUBLIC_REPO_ID}"))
        .await
        .json();
    assert_eq!(followed["full_name"], "acme/shiny");
    let issues = client.get("repos/acme/shiny/issues?state=all").await.json();
    assert!(
        issues
            .as_array()
            .is_some_and(|all| all.iter().all(|i| i["title"] != "Lost"))
    );
    assert_eq!(
        client.get("repos/acme/elsewhere").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn an_old_name_redirects_network_events_to_the_current_network() {
    let server = server().await;
    let client = GoGithub::new(&server).with_token(ALICE_TOKEN);

    // Given
    admin(
        &server,
        Method::PATCH,
        "repos/acme/public",
        Some(&json!({"name": "shiny"})),
    )
    .await;

    // When
    let read = client.get("networks/acme/public/events?per_page=1").await;

    // Then
    let current = format!("{}networks/acme/shiny/events?per_page=1", client.base());
    assert_redirect(&read, StatusCode::MOVED_PERMANENTLY, &current);
    let followed = client.get("networks/acme/shiny/events?per_page=1").await;
    assert_eq!(followed.status, StatusCode::OK);
}

#[tokio::test]
async fn an_old_name_answers_an_anonymous_caller_as_the_current_name_before_it_redirects() {
    let server = server().await;
    let anonymous = GoGithub::new(&server);
    let bob = GoGithub::new(&server).with_token(fixture::BOB_TOKEN);
    let by_id = format!("{}repositories/{PUBLIC_REPO_ID}", anonymous.base());

    // Given a renamed public repository
    admin(
        &server,
        Method::PATCH,
        "repos/acme/public",
        Some(&json!({"name": "shiny"})),
    )
    .await;

    // When an anonymous caller and a signed-in non-admin read its hooks and its issues
    let current_hooks = anonymous.get("repos/acme/shiny/hooks").await;
    let old_hooks = anonymous.get("repos/acme/public/hooks").await;
    let old_issues = anonymous.get("repos/acme/public/issues").await;
    let bob_old_hooks = bob.get("repos/acme/public/hooks").await;

    // Then the anonymous caller gets the current name's refusal at the old name, as GitHub
    // authorizes an anonymous caller before it redirects, and the readable route still redirects
    assert_eq!(current_hooks.status, StatusCode::UNAUTHORIZED);
    assert_eq!(old_hooks.status, StatusCode::UNAUTHORIZED);
    assert_redirect(
        &old_issues,
        StatusCode::MOVED_PERMANENTLY,
        &format!("{by_id}/issues"),
    );

    // And a signed-in caller is redirected first and refused at the current URL, as on GitHub
    assert_redirect(
        &bob_old_hooks,
        StatusCode::MOVED_PERMANENTLY,
        &format!("{by_id}/hooks"),
    );
}

#[tokio::test]
async fn an_old_name_redirects_a_hook_scope_token_that_the_current_name_serves() {
    // Given a renamed private repository of acme and a classic token of alice, an acme admin,
    // with only `read:repo_hook`
    let server = server().await;
    admin(
        &server,
        Method::PATCH,
        "repos/acme/private",
        Some(&json!({"name": "secret"})),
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
                token: HOOK_READ_TOKEN.into(),
                kind: TokenKind::Personal,
                user_id: Some(fixture::ALICE_ID),
                app_id: None,
                installation_id: None,
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: vec!["read:repo_hook".to_owned()],
                expires_at: None,
                revoked: false,
                owner_seeded: true,
                created_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));
    let alice = GoGithub::new(&server).with_token(HOOK_READ_TOKEN);

    // When she lists the hooks at the current name and at the old name
    let current = alice.get("repos/acme/secret/hooks").await;
    let old = alice.get("repos/acme/private/hooks").await;

    // Then the current name serves her and the old name redirects her to it
    assert_eq!(current.status, StatusCode::OK);
    assert_redirect(
        &old,
        StatusCode::MOVED_PERMANENTLY,
        &format!(
            "{}repositories/{}/hooks",
            alice.base(),
            fixture::PRIVATE_REPO_ID
        ),
    );
}

#[tokio::test]
async fn an_old_name_answers_the_repository_installation_as_the_current_name() {
    // Given the fixture App installed on acme/private, which is then renamed
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for mut entry in fixture::seed() {
        if entry["id"] == fixture::INSTALLATION_ID {
            entry["repositories"] = json!([fixture::PUBLIC_REPO, fixture::PRIVATE_REPO]);
        }
        builder = builder.entry(entry);
    }
    let server = builder.start().await;
    admin(
        &server,
        Method::PATCH,
        "repos/acme/private",
        Some(&json!({"name": "secret"})),
    )
    .await;
    let app = GoGithub::new(&server).with_token(APP_JWT);

    // When the App reads its installation at the current name and at the old name
    let current = app.get("repos/acme/secret/installation").await;
    let old = app.get("repos/acme/private/installation").await;

    // Then the current name answers it and the old name redirects to it
    assert_eq!(current.status, StatusCode::OK);
    assert_eq!(current.json()["id"], fixture::INSTALLATION_ID);
    assert_redirect(
        &old,
        StatusCode::MOVED_PERMANENTLY,
        &format!(
            "{}repositories/{}/installation",
            app.base(),
            fixture::PRIVATE_REPO_ID
        ),
    );

    // When an anonymous caller and a personal token read the current, old and a missing name
    for caller in [
        GoGithub::new(&server),
        GoGithub::new(&server).with_token(ALICE_TOKEN),
    ] {
        for path in [
            "repos/acme/secret/installation",
            "repos/acme/private/installation",
            "repos/acme/missing/installation",
        ] {
            // Then each answers 401, so none tells whether the private repository exists
            assert_eq!(
                caller.get(path).await.status,
                StatusCode::UNAUTHORIZED,
                "{path}"
            );
        }
    }
}

#[tokio::test]
async fn an_app_not_installed_on_a_renamed_private_repository_finds_no_installation() {
    // Given the fixture App installed only on acme/public, and acme/private renamed
    let server = server().await;
    admin(
        &server,
        Method::PATCH,
        "repos/acme/private",
        Some(&json!({"name": "secret"})),
    )
    .await;
    let app = GoGithub::new(&server).with_token(APP_JWT);

    for path in [
        "repos/acme/secret/installation",
        "repos/acme/private/installation",
    ] {
        // When the App reads the installation at the current and the old name
        let answer = app.get(path).await;

        // Then neither answers nor redirects
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn a_repository_id_answers_an_anonymous_app_route_401_whether_or_not_it_exists() {
    let server = server().await;
    let anonymous = GoGithub::new(&server);
    let missing = 987_654_321;

    // When an anonymous caller reads the installation at an existing and a missing ID
    for id in [fixture::PRIVATE_REPO_ID, missing] {
        let answer = anonymous
            .get(&format!("repositories/{id}/installation"))
            .await;

        // Then both answer 401, so neither tells whether the repository exists
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{id}");
    }

    // When it reads a route that is not an App route at the missing ID, Then it is not found
    let issues = anonymous
        .get(&format!("repositories/{missing}/issues"))
        .await;
    assert_eq!(issues.status, StatusCode::NOT_FOUND);

    // When the App reads the installation at the missing ID, Then it is not found
    let app = GoGithub::new(&server).with_token(APP_JWT);
    let answer = app
        .get(&format!("repositories/{missing}/installation"))
        .await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_anonymous_caller_of_an_operation_that_needs_sign_in_gets_401_whatever_its_target() {
    let server = server().await;
    let anonymous = GoGithub::new(&server);
    let missing = 987_654_321;

    // When an anonymous caller lists hooks and teams at public, private and missing targets, by
    // name and by ID, and opens an issue in a missing repository
    let paths = [
        "repos/acme/public/hooks".to_owned(),
        "repos/acme/private/hooks".to_owned(),
        "repos/nobody/nothing/hooks".to_owned(),
        format!("repositories/{}/hooks", fixture::PRIVATE_REPO_ID),
        format!("repositories/{missing}/hooks"),
        "orgs/acme/hooks".to_owned(),
        "orgs/nobody/teams".to_owned(),
        format!("organizations/{}/teams", fixture::ORG_ID),
        format!("organizations/{missing}/teams"),
    ];
    let mut answers = Vec::new();
    for path in &paths {
        answers.push((path.as_str(), anonymous.get(path).await));
    }
    let issue = anonymous
        .post("repos/nobody/nothing/issues", &json!({"title": "t"}))
        .await;

    // Then each answers 401, so none tells whether its target exists
    for (path, answer) in &answers {
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{path}");
    }
    assert_eq!(issue.status, StatusCode::UNAUTHORIZED);

    // When it lists the issues of a private and a missing repository, Then neither is found
    for path in [
        "repos/acme/private/issues".to_owned(),
        format!("repositories/{missing}/issues"),
    ] {
        let answer = anonymous.get(&path).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn an_anonymous_caller_must_sign_in_before_an_unsupported_accept_is_refused() {
    let server = server().await;
    let anonymous = GoGithub::new(&server);
    let mut html = HeaderMap::new();
    html.insert(ACCEPT, HeaderValue::from_static("text/html"));

    // When an anonymous caller asks for HTML from hooks and teams, which need a sign-in, and
    // from issues, which GitHub serves publicly
    let mut answers = Vec::new();
    for path in [
        "repos/acme/public/hooks",
        "repos/nobody/nothing/hooks",
        "orgs/acme/teams",
        "repos/acme/public/issues",
        "repos/nobody/nothing/issues",
    ] {
        answers.push((
            path,
            anonymous
                .call_headers(Method::GET, path, html.clone())
                .await,
        ));
    }

    // Then the routes that need a sign-in answer 401 and the public reads 415, as GitHub does
    for (path, answer) in &answers {
        let want = if path.ends_with("/issues") {
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        } else {
            StatusCode::UNAUTHORIZED
        };
        assert_eq!(answer.status, want, "{path}");
    }
}

#[tokio::test]
async fn a_repository_id_answers_a_bad_token_401_whether_or_not_it_exists() {
    let server = server().await;
    let bad = GoGithub::new(&server).with_token("ghp_not_a_real_token");
    let missing = 987_654_321;

    // When a caller with a bad token lists issues at an existing private and a missing ID
    for id in [fixture::PRIVATE_REPO_ID, missing] {
        let answer = bad.get(&format!("repositories/{id}/issues")).await;

        // Then both answer 401, so neither tells whether the repository exists
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{id}");
    }

    // When alice lists issues at the missing ID
    let alice = GoGithub::new(&server).with_token(ALICE_TOKEN);
    let answer = alice.get(&format!("repositories/{missing}/issues")).await;
    let log = server.admin(Method::GET, "log", None).await.json();

    // Then it is not found and the log names the operation and alice
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    let path = format!("/repositories/{missing}/issues");
    let entry = log["entries"]
        .as_array()
        .and_then(|entries| {
            entries
                .iter()
                .rfind(|e| e["path"] == json!(path) && e["status"] == json!(404))
        })
        .unwrap_or_else(|| panic!("no log entry in {log}"));
    assert_eq!(entry["operation_id"], json!("issues/list-for-repo"));
    assert_eq!(entry["actor"], json!(fixture::ALICE));

    // When alice reads a route without a handler at the missing ID, Then it is not implemented
    // before the ID is looked up
    let views = alice
        .get(&format!("repositories/{missing}/traffic/views"))
        .await;
    assert_eq!(views.status, StatusCode::NOT_IMPLEMENTED);
}

#[tokio::test]
async fn an_organization_id_keeps_the_owner_of_the_repository_a_team_route_names() {
    // Given a team of acme with access to acme/public, and bob's own repository named public
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for entry in fixture::seed().into_iter().chain([
        json!({"kind": "team", "id": 6201, "org": "acme", "name": "Docs",
               "members": [{"login": "alice"}],
               "repositories": [{"repository": "acme/public", "permission": "write"}]}),
        json!({"kind": "repository", "owner": "bob", "name": "public", "visibility": "public"}),
    ]) {
        builder = builder.entry(entry);
    }
    let server = builder.start().await;
    let alice = GoGithub::new(&server).with_token(ALICE_TOKEN);

    for (owner, status) in [
        ("acme", StatusCode::NO_CONTENT),
        ("bob", StatusCode::NOT_FOUND),
    ] {
        // When alice checks the team's access to {owner}/public by the org's login and by its ID
        let tail = format!("teams/docs/repos/{owner}/public");
        let by_login = alice.get(&format!("orgs/acme/{tail}")).await;
        let by_id = alice
            .get(&format!("organizations/{}/{tail}", fixture::ORG_ID))
            .await;

        // Then both answer as GitHub does for that repository
        assert_eq!(by_login.status, status, "{owner}");
        assert_eq!(by_id.status, status, "{owner}");
        assert_eq!(by_id.body, by_login.body, "{owner}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repository_id_reads_its_own_repository_while_its_name_changes_hands() {
    // Given acme/public, the only repository with a tag, and acme/private, which swap names
    // over and over while readers list the tag refs at the ID of acme/public
    const READERS: usize = 3;
    const READS: usize = 300;
    let server = server().await;

    // When
    let mut readers = tokio::task::JoinSet::new();
    for _ in 0..READERS {
        let alice = GoGithub::new(&server).with_token(ALICE_TOKEN);
        readers.spawn(async move {
            let mut answers = Vec::with_capacity(READS);
            for _ in 0..READS {
                let answer = alice
                    .get(&format!(
                        "repositories/{PUBLIC_REPO_ID}/git/matching-refs/tags"
                    ))
                    .await;
                answers.push((answer.status, answer.json()));
            }
            answers
        });
    }
    let mut answers = Vec::new();
    loop {
        while let Some(read) = readers.try_join_next() {
            answers.extend(read.unwrap());
        }
        if readers.is_empty() {
            break;
        }
        for (from, to) in [
            ("public", "swap"),
            ("private", "public"),
            ("swap", "private"),
        ] {
            let path = format!("repos/acme/{from}");
            admin(&server, Method::PATCH, &path, Some(&json!({"name": to}))).await;
        }
    }

    // Then each read answers the tag of acme/public, never a redirect or the other repository
    assert_eq!(answers.len(), READERS * READS);
    for (status, refs) in answers {
        assert_eq!(status, StatusCode::OK, "{refs}");
        let names: Vec<&Value> = refs
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| &r["ref"])
            .collect();
        assert_eq!(names, [&json!("refs/tags/v1.0.0")], "{refs}");
    }
}

#[tokio::test]
async fn an_old_name_of_a_deleted_repository_answers_not_found() {
    let server = server().await;
    let client = GoGithub::new(&server).with_token(ALICE_TOKEN);

    // Given a renamed repository whose old name redirects
    admin(
        &server,
        Method::PATCH,
        "repos/acme/public",
        Some(&json!({"name": "shiny"})),
    )
    .await;
    assert_eq!(
        client.get("repos/acme/public").await.status,
        StatusCode::MOVED_PERMANENTLY
    );

    // When the repository is deleted
    admin(&server, Method::DELETE, "repos/acme/shiny", None).await;

    // Then its old name, its current name and its ID answer 404
    for path in [
        "repos/acme/public",
        "repos/acme/public/issues",
        "repos/acme/shiny",
        &format!("repositories/{PUBLIC_REPO_ID}"),
    ] {
        assert_eq!(
            client.get(path).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

#[tokio::test]
async fn an_old_name_of_a_hidden_repository_answers_not_found() {
    let server = server().await;

    // Given
    admin(
        &server,
        Method::PATCH,
        "repos/acme/private",
        Some(&json!({"name": "secret"})),
    )
    .await;

    // When
    let anonymous = GoGithub::new(&server).get("repos/acme/private").await;
    let member = GoGithub::new(&server)
        .with_token(ALICE_TOKEN)
        .get("repos/acme/private")
        .await;

    // Then
    assert_eq!(anonymous.status, StatusCode::NOT_FOUND);
    assert_eq!(member.status, StatusCode::MOVED_PERMANENTLY);
}

#[tokio::test]
async fn an_old_name_of_a_private_repository_asks_for_org_sso_before_it_redirects() {
    // Given a renamed private repository of acme, which enforces SSO, and an OAuth user token of
    // alice without an SSO authorization
    let server = server().await;
    admin(
        &server,
        Method::PATCH,
        "repos/acme/private",
        Some(&json!({"name": "secret"})),
    )
    .await;
    let store = &server.server.services().store;
    store
        .update(|tx| {
            let mut org = (**tx.table::<Accounts>().get(fixture::ORG_ID).expect("acme")).clone();
            org.sso_enforced = true;
            tx.table_mut::<Accounts>().replace(org)?;
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: ALICE_OAUTH_TOKEN.into(),
                kind: TokenKind::User,
                user_id: Some(fixture::ALICE_ID),
                app_id: None,
                installation_id: None,
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: vec!["repo".to_owned()],
                expires_at: None,
                revoked: false,
                owner_seeded: true,
                created_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));
    let alice = GoGithub::new(&server).with_token(ALICE_OAUTH_TOKEN);
    let graphql = Graphql::new(GoGithub::new(&server).with_token(ALICE_OAUTH_TOKEN));
    let old_names = ["repos/acme/private", "networks/acme/private/events"];
    let by_name =
        "query($name: String!) { repository(owner: \"acme\", name: $name) { nameWithOwner } }";

    // When she reads the current name and the old names
    let current = alice.get("repos/acme/secret").await;
    let mut answers = vec![current];
    for path in old_names {
        answers.push(alice.get(path).await);
    }

    // Then each answers 403 with the SSO header and no location
    for answer in &answers {
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{:?}", answer.body);
        assert!(answer.header("x-github-sso").starts_with("required; url="));
        assert!(!answer.headers.contains_key("location"));
    }

    // Then GraphQL answers FORBIDDEN at the current and the old name
    for name in ["secret", "private"] {
        let answer = graphql.query(by_name, &json!({"name": name})).await.json();
        assert_eq!(answer["data"]["repository"], Value::Null, "{answer}");
        assert_eq!(answer["errors"][0]["type"], "FORBIDDEN", "{answer}");
    }

    // When the token is authorized for acme's SSO
    store
        .update(|tx| hubdouble_auth::record_sso(tx, fixture::ALICE_ID, fixture::ORG_ID))
        .unwrap_or_else(|error| panic!("{error}"));

    // Then the old names redirect
    for path in old_names {
        assert_eq!(
            alice.get(path).await.status,
            StatusCode::MOVED_PERMANENTLY,
            "{path}"
        );
    }
    for name in ["secret", "private"] {
        let answer = graphql.query(by_name, &json!({"name": name})).await.json();
        assert_eq!(
            answer["data"]["repository"]["nameWithOwner"], "acme/secret",
            "{answer}"
        );
    }
}

#[tokio::test]
async fn a_transfer_and_an_owner_rename_keep_every_old_name() {
    let server = server().await;
    let client = GoGithub::new(&server).with_token(ALICE_TOKEN);
    let by_id = format!("{}repositories/{PUBLIC_REPO_ID}", client.base());

    // Given
    admin(
        &server,
        Method::PATCH,
        "repos/acme/public",
        Some(&json!({"owner": "alice"})),
    )
    .await;
    admin(
        &server,
        Method::PATCH,
        "installation-target/alice",
        Some(&json!({"login": "alice-next"})),
    )
    .await;

    // When
    let first = client.get("repos/acme/public").await;
    let second = client.get("repos/alice/public").await;
    let current = client.get("repos/alice-next/public").await;

    // Then
    assert_redirect(&first, StatusCode::MOVED_PERMANENTLY, &by_id);
    assert_redirect(&second, StatusCode::MOVED_PERMANENTLY, &by_id);
    assert_eq!(current.status, StatusCode::OK);
    assert_eq!(current.json()["full_name"], "alice-next/public");
}

#[tokio::test]
async fn a_new_repository_takes_an_old_name_back() {
    let server = server().await;
    let client = GoGithub::new(&server).with_token(ALICE_TOKEN);

    // Given
    admin(
        &server,
        Method::PATCH,
        "repos/acme/public",
        Some(&json!({"name": "shiny"})),
    )
    .await;
    admin(
        &server,
        Method::POST,
        "repository",
        Some(
            &json!({"owner": "acme", "name": "public", "visibility": "public",
                     "files": {"README.md": "# new\n"}}),
        ),
    )
    .await;
    let taken = client.get("repos/acme/public").await;

    // When
    admin(&server, Method::DELETE, "repos/acme/public", None).await;

    // Then
    assert_eq!(taken.status, StatusCode::OK);
    assert_ne!(taken.json()["id"], PUBLIC_REPO_ID);
    assert_eq!(
        client.get("repos/acme/public").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_repository_name_takes_at_most_100_characters() {
    // Given names of 100 and 101 characters
    let server = server().await;
    let (fits, over) = ("a".repeat(100), "b".repeat(101));

    // When an admin creates a repository and renames one with each
    let create =
        |name: &str| json!({"owner": "acme", "name": name, "files": {"README.md": "# r\n"}});
    let created = server
        .admin(Method::POST, "repository", Some(&create(&fits)))
        .await;
    let refused = server
        .admin(Method::POST, "repository", Some(&create(&over)))
        .await;
    let renamed = server
        .admin(
            Method::PATCH,
            "repos/acme/public",
            Some(&json!({"name": over})),
        )
        .await;

    // Then only the name within GitHub's 100 characters is taken
    assert!(created.status.is_success());
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(renamed.status, StatusCode::UNPROCESSABLE_ENTITY);
    let client = GoGithub::new(&server).with_token(ALICE_TOKEN);
    assert_eq!(
        client.get(&format!("repos/acme/{fits}")).await.status,
        StatusCode::OK
    );
    assert_eq!(client.get("repos/acme/public").await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_repository_name_cannot_end_in_dot_wiki_or_dot_git() {
    // Given names that end in .wiki or .git, and names that only hold them
    let server = server().await;
    let create =
        |name: &str| json!({"owner": "acme", "name": name, "files": {"README.md": "# r\n"}});
    let names = [
        ("docs.wiki", false),
        ("docs.git", false),
        ("docs.wikis", true),
        ("docs.gits", true),
        ("docs.GIT", true),
    ];
    let mut created = Vec::new();

    // When an admin creates a repository with each and renames one to each suffix
    for (name, _) in names {
        let answer = server
            .admin(Method::POST, "repository", Some(&create(name)))
            .await;
        created.push((name, answer.status));
    }
    let mut renamed = Vec::new();
    for name in ["public.WIKI", "public.git"] {
        let answer = server
            .admin(
                Method::PATCH,
                "repos/acme/public",
                Some(&json!({"name": name})),
            )
            .await;
        renamed.push((name, answer.status));
    }

    // Then GitHub's wiki suffix and the clone URL suffix are refused wherever the name is set
    for ((name, status), (_, taken)) in created.into_iter().zip(names) {
        if taken {
            assert!(status.is_success(), "{name}: {status}");
        } else {
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
        }
    }
    assert_eq!(
        renamed,
        [
            ("public.WIKI", StatusCode::UNPROCESSABLE_ENTITY),
            ("public.git", StatusCode::UNPROCESSABLE_ENTITY),
        ]
    );
}

#[tokio::test]
async fn a_login_takes_at_most_39_characters() {
    // Given logins of 39 and 40 characters
    let server = server().await;
    let (fits, over) = ("a".repeat(39), "b".repeat(40));

    // When an admin creates a user with each, an organization with the longer, and renames alice
    let account = |login: &str| json!({"login": login});
    let created = server
        .admin(Method::POST, "user", Some(&account(&fits)))
        .await;
    let refused_user = server
        .admin(Method::POST, "user", Some(&account(&over)))
        .await;
    let refused_org = server
        .admin(Method::POST, "org", Some(&account(&over)))
        .await;
    let renamed = server
        .admin(
            Method::PATCH,
            "installation-target/alice",
            Some(&json!({"login": over})),
        )
        .await;

    // Then only the login within GitHub's 39 characters is taken
    assert!(created.status.is_success());
    assert_eq!(refused_user.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(refused_org.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(renamed.status, StatusCode::UNPROCESSABLE_ENTITY);
    let client = GoGithub::new(&server).with_token(ALICE_TOKEN);
    assert_eq!(
        client.get(&format!("users/{fits}")).await.status,
        StatusCode::OK
    );
    assert_eq!(
        client.get(&format!("users/{over}")).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(client.get("users/alice").await.status, StatusCode::OK);
}

#[tokio::test]
async fn only_a_managed_user_login_ends_in_an_enterprise_shortcode() {
    // Given a managed user login, the same shape for an organization, with a long shortcode, and
    // with handles that GitHub's normalization never makes
    let server = server().await;
    let account = |login: &str| json!({"login": login});

    // When an admin creates each
    let user = server
        .admin(Method::POST, "user", Some(&account("mona-cat_octo")))
        .await;
    let org = server
        .admin(Method::POST, "org", Some(&account("acme-corp_octo")))
        .await;
    let mut refused = Vec::new();
    for login in [
        "mona_octocorp1",
        "The--Octocat_octo",
        "-The-Octocat_octo",
        "The-Octocat-_octo",
    ] {
        let answer = server
            .admin(Method::POST, "user", Some(&account(login)))
            .await;
        refused.push((login, answer.status));
    }

    // Then only the user with a normalized handle and a shortcode of 3 to 8 characters is taken
    assert!(user.status.is_success());
    assert_eq!(org.status, StatusCode::UNPROCESSABLE_ENTITY);
    for (login, status) in refused {
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{login}");
    }
    let client = GoGithub::new(&server).with_token(ALICE_TOKEN);
    assert_eq!(
        client.get("users/mona-cat_octo").await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn graphql_follows_renames_unless_asked_not_to() {
    let server = server().await;
    let graphql = Graphql::new(GoGithub::new(&server).with_token(ALICE_TOKEN));
    let query = "query($follow: Boolean!) { repository(owner: \"acme\", name: \"public\", \
                 followRenames: $follow) { nameWithOwner } }";

    // Given
    admin(
        &server,
        Method::PATCH,
        "repos/acme/public",
        Some(&json!({"name": "shiny"})),
    )
    .await;

    // When
    let followed = graphql.query(query, &json!({"follow": true})).await.json();
    let refused = graphql.query(query, &json!({"follow": false})).await.json();

    // Then
    assert_eq!(
        followed["data"]["repository"]["nameWithOwner"],
        "acme/shiny"
    );
    assert_eq!(refused["data"]["repository"], Value::Null);
    assert_eq!(refused["errors"][0]["type"], "NOT_FOUND");
}
