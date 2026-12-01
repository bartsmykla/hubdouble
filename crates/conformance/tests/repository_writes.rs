use http::{Method, StatusCode};
use hubdouble_hooks::{ContentType, Hook, HookOwner, Hooks};
use hubdouble_model::{Clock, Timestamp, Token, TokenKind};
use hubdouble_store::{
    CheckRuns, Environments, Installations, Issues, Releases, Repos, Rulesets, Statuses, Teams,
    Tokens,
};
use hubdouble_testkit::fixture::{
    ALICE_ID, ALICE_TOKEN, APP_PUBLIC_KEY, BOB_ID, BOB_TOKEN, CAROL_TOKEN, ORG_ID, PUBLIC_REPO_ID,
    SSO_ORG_ID, WEBHOOK_SECRET, WEBHOOK_URL_ENV,
};
use hubdouble_testkit::{Answer, Delivery, GoGithub, TestServer, validate};
use serde_json::{Value, json};

const DOOMED_REPO_ID: i64 = 3201;
const TEAM_ID: i64 = 6201;
const DELETER_TOKEN: &str = "ghp_de1e7e000000000000000000000000000000";
const BOB_DELETER_TOKEN: &str = "ghp_b0bde1e7e0000000000000000000000000000";
const LIMITED_TOKEN: &str = "ghs_11417ed0000000000000000000000000000000";
const PUBLIC_ONLY_TOKEN: &str = "ghp_9b11c0000000000000000000000000000000";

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

fn alice(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(ALICE_TOKEN)
}

fn personal_token(server: &TestServer, token: &str, user_id: i64, scopes: &[&str]) {
    let now = server.clock.now();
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
                user_id: Some(user_id),
                repo_ids: None,
                permissions: std::collections::BTreeMap::new(),
                scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: now,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("insert the token: {e:?}"));
}

fn watcher() -> Vec<Value> {
    vec![
        json!({"kind": "app", "id": 4002, "slug": "watcher", "owner": "acme",
               "public_key": APP_PUBLIC_KEY,
               "webhook": {"url": format!("{{{{env \"{WEBHOOK_URL_ENV}\"}}}}"),
                           "secret": WEBHOOK_SECRET},
               "permissions": {"metadata": "read"},
               "events": ["repository"]}),
        json!({"kind": "installation", "id": 5002, "app": "watcher", "account": "acme",
               "repository_selection": "all"}),
    ]
}

fn organization_hook(server: &TestServer, events: &[&str]) {
    let url = server.receiver.url().to_owned();
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Hooks>().insert(Hook {
                id,
                owner: HookOwner::Org(ORG_ID),
                url,
                content_type: ContentType::Json,
                secret: Some(WEBHOOK_SECRET.to_owned()),
                insecure_ssl: false,
                events: events.iter().map(|e| (*e).to_owned()).collect(),
                active: true,
                created_at: Timestamp::SEED,
                updated_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("insert the hook: {e:?}"));
}

async fn deliveries(server: &TestServer) -> Vec<Delivery> {
    let drained = server.admin(Method::POST, "hooks/drain", None).await;
    assert_eq!(drained.status, StatusCode::NO_CONTENT);
    let received = server.receiver.received().await;
    for delivery in &received {
        assert!(
            delivery.signed_with(WEBHOOK_SECRET),
            "{} is not signed with the webhook secret",
            delivery.header("x-github-event")
        );
    }
    received
}

fn actions(deliveries: &[Delivery]) -> Vec<String> {
    deliveries
        .iter()
        .filter(|d| d.header("x-github-event") == "repository")
        .map(|d| d.json()["action"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn delivered(deliveries: &[Delivery], action: &str) -> Value {
    let found = deliveries
        .iter()
        .find(|d| d.header("x-github-event") == "repository" && d.json()["action"] == action)
        .unwrap_or_else(|| panic!("no repository.{action} in {:?}", actions(deliveries)));
    assert!(
        found.signed_with(WEBHOOK_SECRET),
        "repository.{action} is not signed with the webhook secret"
    );
    let payload = found.json();
    if let Err(e) = validate::webhook_payload("repository", Some(action), &payload) {
        panic!("repository.{action}: {e:?}");
    }
    payload
}

async fn patch(client: &GoGithub, path: &str, body: Value) -> Answer {
    client.call_json(Method::PATCH, path, &body).await
}

fn field(answer: &Answer) -> Value {
    answer.json()["errors"][0]["field"].clone()
}

#[tokio::test]
async fn a_member_creates_an_initialized_repository_in_the_org_and_its_app_hears_created() {
    // Given an App on every repository of the org that subscribes to repository, and a team
    let mut entries = watcher();
    entries.push(json!({"kind": "team", "id": TEAM_ID, "org": "acme", "name": "Builders"}));
    let server = start(entries).await;
    let bob = GoGithub::new(&server).with_token(BOB_TOKEN);

    // When a member creates a repository with a name that holds a space, a README and a team
    let created = bob
        .post(
            "orgs/acme/repos",
            &json!({"name": "fresh start", "description": "A fresh start",
                    "homepage": "https://example.com", "auto_init": true, "has_wiki": false,
                    "allow_squash_merge": false,
                    "merge_commit_title": "PR_TITLE", "merge_commit_message": "PR_BODY",
                    "team_id": TEAM_ID}),
        )
        .await;
    let read = bob.get("repos/acme/fresh-start").await;
    let teams = alice(&server).get("repos/acme/fresh-start/teams").await;
    let got = deliveries(&server).await;

    // Then GitHub answers the full repository under the cleaned name, with the member as admin
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let repo = created.json();
    assert_eq!(repo["full_name"], json!("acme/fresh-start"));
    assert!(
        created
            .header("location")
            .ends_with("/repos/acme/fresh-start")
    );
    assert_eq!(repo["description"], json!("A fresh start"));
    assert_eq!(repo["homepage"], json!("https://example.com"));
    assert_eq!(repo["private"], json!(false));
    assert_eq!(repo["default_branch"], json!("main"));
    assert_eq!(repo["has_wiki"], json!(false));
    assert_eq!(repo["allow_squash_merge"], json!(false));
    assert_eq!(repo["merge_commit_title"], json!("PR_TITLE"));
    assert_eq!(repo["merge_commit_message"], json!("PR_BODY"));
    assert_eq!(repo["permissions"]["admin"], json!(true));
    assert_eq!(repo["organization"]["login"], json!("acme"));
    assert_eq!(read.status, StatusCode::OK);
    assert!(read.json()["pushed_at"].is_string(), "{}", read.json());

    // Then the team reads it and the App hears created from the member
    assert_eq!(teams.status, StatusCode::OK);
    assert_eq!(teams.json()[0]["id"], json!(TEAM_ID));
    assert_eq!(teams.json()[0]["permission"], json!("pull"));
    let payload = delivered(&got, "created");
    assert_eq!(
        payload["repository"]["full_name"],
        json!("acme/fresh-start")
    );
    assert_eq!(payload["sender"]["login"], json!("bob"));
}

#[tokio::test]
async fn an_initialized_repository_holds_a_readme_commit_signed_by_github() {
    // Given
    let server = start(Vec::new()).await;
    let client = alice(&server);

    // When
    let created = client
        .post(
            "user/repos",
            &json!({"name": "notes", "description": "My notes", "auto_init": true}),
        )
        .await;
    let commit = client.get("repos/alice/notes/commits/main").await;
    let readme = client
        .call_headers(
            Method::GET,
            "repos/alice/notes/contents/README.md",
            http::HeaderMap::from_iter([(
                http::header::ACCEPT,
                http::HeaderValue::from_static("application/vnd.github.raw"),
            )]),
        )
        .await;

    // Then the default branch has one commit by the user, committed and signed by GitHub
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    assert_eq!(commit.status, StatusCode::OK, "{:?}", commit.body);
    let commit = commit.json();
    assert_eq!(commit["commit"]["message"], json!("Initial commit"));
    assert_eq!(
        commit["commit"]["author"]["email"],
        json!("alice@example.com")
    );
    assert_eq!(commit["commit"]["committer"]["name"], json!("GitHub"));
    assert_eq!(commit["commit"]["verification"]["verified"], json!(true));
    assert_eq!(commit["parents"], json!([]));
    assert_eq!(readme.status, StatusCode::OK);
    assert_eq!(&readme.body[..], b"# notes\nMy notes\n");
}

#[tokio::test]
async fn a_user_creates_a_private_repository_that_only_they_see() {
    // Given a token with public_repo only beside the user's default token
    let server = start(Vec::new()).await;
    personal_token(&server, PUBLIC_ONLY_TOKEN, ALICE_ID, &["public_repo"]);
    let client = alice(&server);
    let narrow = GoGithub::new(&server).with_token(PUBLIC_ONLY_TOKEN);

    // When
    let refused = narrow
        .post("user/repos", &json!({"name": "diary", "private": true}))
        .await;
    let created = client
        .post("user/repos", &json!({"name": "diary", "private": true}))
        .await;
    let own = client.get("user/repos?visibility=private").await;
    let other = GoGithub::new(&server)
        .with_token(BOB_TOKEN)
        .get("repos/alice/diary")
        .await;

    // Then a token without repo is refused, and the repository is empty, private and the owner's
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(refused.header("x-accepted-oauth-scopes"), "repo");
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let repo = created.json();
    assert_eq!(repo["owner"]["login"], json!("alice"));
    assert_eq!(repo["private"], json!(true));
    assert_eq!(repo["visibility"], json!("private"));
    assert_eq!(repo["pushed_at"], repo["created_at"]);
    assert_eq!(repo["organization"], Value::Null);
    let own = own.json();
    let names: Vec<&str> = own
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["full_name"].as_str())
        .collect();
    assert!(names.contains(&"alice/diary"), "{names:?}");
    assert_eq!(other.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn create_refuses_a_missing_name_a_taken_name_and_an_outsider() {
    // Given
    let server = start(Vec::new()).await;
    let client = alice(&server);
    let carol = GoGithub::new(&server).with_token(CAROL_TOKEN);

    // When
    let unnamed = client.post("user/repos", &json!({})).await;
    let taken = client
        .post("orgs/acme/repos", &json!({"name": "Public"}))
        .await;
    let invalid = client.post("user/repos", &json!({"name": ".."})).await;
    let internal = client
        .post(
            "user/repos",
            &json!({"name": "inside", "visibility": "internal"}),
        )
        .await;
    let outsider = carol
        .post("orgs/acme/repos", &json!({"name": "mine"}))
        .await;
    let member_setting = GoGithub::new(&server)
        .with_token(BOB_TOKEN)
        .post(
            "orgs/acme/repos",
            &json!({"name": "tidy", "delete_branch_on_merge": true}),
        )
        .await;
    let message_alone = client
        .post(
            "user/repos",
            &json!({"name": "alone", "squash_merge_commit_message": "BLANK"}),
        )
        .await;
    let nowhere = client
        .post("orgs/nobody/repos", &json!({"name": "mine"}))
        .await;

    // Then each is refused and nothing is created
    assert_eq!(unnamed.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field(&unnamed), json!("name"));
    assert_eq!(unnamed.json()["errors"][0]["code"], json!("missing_field"));
    assert_eq!(taken.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field(&taken), json!("name"));
    assert_eq!(member_setting.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field(&member_setting), json!("delete_branch_on_merge"));
    assert_eq!(message_alone.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field(&message_alone), json!("squash_merge_commit_title"));
    assert_eq!(invalid.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(internal.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field(&internal), json!("visibility"));
    assert_eq!(outsider.status, StatusCode::FORBIDDEN);
    assert_eq!(nowhere.status, StatusCode::NOT_FOUND);
    let count = server
        .server
        .services()
        .store
        .view(|tx| Ok(tx.table::<Repos>().len()))
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(count, 2);
}

#[tokio::test]
async fn an_update_delivers_edited_renamed_privatized_archived_unarchived_and_publicized() {
    // Given an App on every repository of the org that subscribes to repository
    let server = start(watcher()).await;
    let client = alice(&server);

    // When the repository is edited and renamed, made private, archived, unarchived and made public
    let edited = client
        .call_json(
            Method::PATCH,
            "repos/acme/public",
            &json!({"name": "prompts", "description": "Prompts", "homepage": "https://example.com",
                    "default_branch": "develop", "has_issues": false, "is_template": true,
                    "allow_auto_merge": true, "allow_update_branch": true,
                    "web_commit_signoff_required": true,
                    "squash_merge_commit_title": "PR_TITLE",
                    "squash_merge_commit_message": "PR_BODY"}),
        )
        .await;
    let old_name = client.get("repos/acme/public").await;
    let renamed = "repos/acme/prompts";
    let private = patch(&client, renamed, json!({"private": true})).await;
    let archived = patch(&client, renamed, json!({"archived": true})).await;
    let unarchived = patch(&client, renamed, json!({"archived": false})).await;
    let public = patch(&client, renamed, json!({"visibility": "public"})).await;
    let got = deliveries(&server).await;

    // Then each answer is the full repository after its change
    assert_eq!(edited.status, StatusCode::OK, "{:?}", edited.body);
    let repo = edited.json();
    assert_eq!(repo["id"], json!(PUBLIC_REPO_ID));
    assert_eq!(repo["full_name"], json!("acme/prompts"));
    assert_eq!(repo["description"], json!("Prompts"));
    assert_eq!(repo["homepage"], json!("https://example.com"));
    assert_eq!(repo["default_branch"], json!("develop"));
    assert_eq!(repo["has_issues"], json!(false));
    assert_eq!(repo["is_template"], json!(true));
    assert_eq!(repo["allow_auto_merge"], json!(true));
    assert_eq!(repo["allow_update_branch"], json!(true));
    assert_eq!(repo["web_commit_signoff_required"], json!(true));
    assert_eq!(repo["squash_merge_commit_title"], json!("PR_TITLE"));
    assert_eq!(repo["squash_merge_commit_message"], json!("PR_BODY"));
    assert_eq!(repo["use_squash_pr_title_as_default"], json!(true));
    assert_eq!(old_name.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(private.json()["visibility"], json!("private"));
    assert_eq!(archived.json()["archived"], json!(true));
    assert_eq!(unarchived.json()["archived"], json!(false));
    assert_eq!(public.json()["private"], json!(false));

    // Then the App hears each action from the user, in order
    assert_eq!(
        actions(&got),
        [
            "edited",
            "renamed",
            "privatized",
            "archived",
            "unarchived",
            "publicized"
        ]
    );
    let changes = &delivered(&got, "edited")["changes"];
    assert_eq!(changes.get("description"), Some(&json!({"from": null})));
    assert_eq!(changes.get("homepage"), Some(&json!({"from": null})));
    assert_eq!(changes["default_branch"]["from"], json!("main"));
    let renamed = delivered(&got, "renamed");
    assert_eq!(
        renamed["changes"]["repository"]["name"]["from"],
        json!("public")
    );
    assert_eq!(renamed["repository"]["name"], json!("prompts"));
    assert_eq!(renamed["sender"]["login"], json!("alice"));
    assert_eq!(
        delivered(&got, "privatized")["repository"]["private"],
        json!(true)
    );
    assert_eq!(
        delivered(&got, "archived")["repository"]["archived"],
        json!(true)
    );
    assert_eq!(
        delivered(&got, "unarchived")["repository"]["archived"],
        json!(false)
    );
    assert_eq!(
        delivered(&got, "publicized")["repository"]["private"],
        json!(false)
    );
}

#[tokio::test]
async fn an_archived_repository_takes_only_the_update_that_unarchives_it() {
    // Given an archived repository
    let server = start(Vec::new()).await;
    let client = alice(&server);
    let archived = client
        .call_json(
            Method::PATCH,
            "repos/acme/public",
            &json!({"archived": true}),
        )
        .await;
    assert_eq!(archived.status, StatusCode::OK);

    // When
    let edit = client
        .call_json(
            Method::PATCH,
            "repos/acme/public",
            &json!({"description": "late"}),
        )
        .await;
    let topics = client
        .call_json(
            Method::PUT,
            "repos/acme/public/topics",
            &json!({"names": ["late"]}),
        )
        .await;
    let both = client
        .call_json(
            Method::PATCH,
            "repos/acme/public",
            &json!({"archived": false, "description": "back"}),
        )
        .await;

    // Then only the update that unarchives is taken
    assert_eq!(edit.status, StatusCode::FORBIDDEN);
    assert_eq!(topics.status, StatusCode::FORBIDDEN);
    assert_eq!(both.status, StatusCode::OK);
    assert_eq!(both.json()["archived"], json!(false));
    assert_eq!(both.json()["description"], json!("back"));
}

#[tokio::test]
async fn update_refuses_a_taken_name_an_absent_branch_and_a_caller_without_admin() {
    // Given a member of the org without a role on the repository
    let server = start(Vec::new()).await;
    let client = alice(&server);
    let bob = GoGithub::new(&server).with_token(BOB_TOKEN);

    // When
    let taken = client
        .call_json(
            Method::PATCH,
            "repos/acme/public",
            &json!({"name": "private"}),
        )
        .await;
    let branch = client
        .call_json(
            Method::PATCH,
            "repos/acme/public",
            &json!({"default_branch": "absent"}),
        )
        .await;
    let title = client
        .call_json(
            Method::PATCH,
            "repos/acme/public",
            &json!({"merge_commit_title": "SUBJECT"}),
        )
        .await;
    let message_alone = patch(
        &client,
        "repos/acme/public",
        json!({"merge_commit_message": "PR_BODY"}),
    )
    .await;
    let no_method = patch(
        &client,
        "repos/acme/public",
        json!({"allow_merge_commit": false, "allow_squash_merge": false,
               "allow_rebase_merge": false}),
    )
    .await;
    let unmergeable = client
        .post(
            "user/repos",
            &json!({"name": "stuck", "allow_merge_commit": false,
                    "allow_squash_merge": false, "allow_rebase_merge": false}),
        )
        .await;
    let member = bob
        .call_json(
            Method::PATCH,
            "repos/acme/public",
            &json!({"description": "mine"}),
        )
        .await;
    let read = client.get("repos/acme/public").await;

    // Then each is refused and the repository is as it was
    assert_eq!(taken.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field(&taken), json!("name"));
    assert_eq!(branch.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field(&branch), json!("default_branch"));
    assert_eq!(message_alone.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field(&message_alone), json!("merge_commit_title"));
    assert_eq!(title.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(no_method.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field(&no_method), json!("merge_commit_allowed"));
    assert_eq!(no_method.json()["errors"][0]["code"], json!("invalid"));
    assert_eq!(unmergeable.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(read.json()["allow_merge_commit"], json!(true));
    assert_eq!(member.status, StatusCode::FORBIDDEN);
    assert_eq!(read.json()["name"], json!("public"));
    assert_eq!(read.json()["default_branch"], json!("main"));
    assert_eq!(read.json()["description"], Value::Null);
}

#[tokio::test]
async fn replacing_topics_saves_them_lowercase_and_delivers_edited() {
    // Given an App on every repository of the org that subscribes to repository
    let server = start(watcher()).await;
    let client = alice(&server);

    // When
    let replaced = client
        .call_json(
            Method::PUT,
            "repos/acme/public/topics",
            &json!({"names": ["Rust", "github-api", "rust"]}),
        )
        .await;
    let page = client
        .get("repos/acme/public/topics?per_page=1&page=2")
        .await;
    let repo = client.get("repos/acme/public").await;
    let cleared = client
        .call_json(
            Method::PUT,
            "repos/acme/public/topics",
            &json!({"names": []}),
        )
        .await;
    let got = deliveries(&server).await;

    // Then
    assert_eq!(replaced.status, StatusCode::OK, "{:?}", replaced.body);
    assert_eq!(replaced.json(), json!({"names": ["rust", "github-api"]}));
    assert_eq!(page.json(), json!({"names": ["github-api"]}));
    assert!(page.header("link").contains("rel=\"prev\""));
    assert_eq!(repo.json()["topics"], json!(["rust", "github-api"]));
    assert_eq!(cleared.json(), json!({"names": []}));
    assert_eq!(actions(&got), ["edited", "edited"]);
    let first = delivered(&got, "edited");
    assert_eq!(first["changes"]["topics"]["from"], json!([]));
    assert_eq!(first["repository"]["topics"], json!(["rust", "github-api"]));
}

#[tokio::test]
async fn replacing_topics_refuses_a_bad_topic_too_many_topics_and_a_body_without_names() {
    // Given
    let server = start(Vec::new()).await;
    let client = alice(&server);
    let many: Vec<String> = (0..21).map(|n| format!("topic-{n}")).collect();

    // When
    let bad = client
        .call_json(
            Method::PUT,
            "repos/acme/public/topics",
            &json!({"names": ["-leading-hyphen"]}),
        )
        .await;
    let long = client
        .call_json(
            Method::PUT,
            "repos/acme/public/topics",
            &json!({"names": ["a".repeat(51)]}),
        )
        .await;
    let crowded = client
        .call_json(
            Method::PUT,
            "repos/acme/public/topics",
            &json!({"names": many}),
        )
        .await;
    let unnamed = client
        .call_json(Method::PUT, "repos/acme/public/topics", &json!({}))
        .await;
    let kept = client
        .call_json(
            Method::PUT,
            "repos/acme/public/topics",
            &json!({"names": ["kept"]}),
        )
        .await;
    let array = client
        .call_json(Method::PUT, "repos/acme/public/topics", &json!([[]]))
        .await;
    let not_strings = client
        .call_json(
            Method::PUT,
            "repos/acme/public/topics",
            &json!({"names": "rust"}),
        )
        .await;
    let read = client.get("repos/acme/public/topics").await;

    // Then
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(long.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(crowded.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(unnamed.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(kept.status, StatusCode::OK);
    assert_eq!(array.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(not_strings.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(read.json(), json!({"names": ["kept"]}));
}

fn doomed_rows() -> Vec<Value> {
    let full = "acme/doomed";
    vec![
        json!({"kind": "repository", "id": DOOMED_REPO_ID, "owner": "acme", "name": "doomed",
               "visibility": "public", "has_issues": true,
               "files": {"README.md": "# doomed\n"},
               "commits": [{"branch": "feature", "message": "add the feature",
                            "files": {"src/feature.txt": "feature\n"}}]}),
        json!({"kind": "pull_request", "repository": full, "user": "alice",
               "title": "Ship the feature", "head": "feature", "base": "main"}),
        json!({"kind": "check_run", "repository": full, "app": "fixture-app",
               "name": "build", "head_sha": "main"}),
        json!({"kind": "status", "repository": full, "sha": "main", "creator": "alice",
               "state": "pending", "context": "ci"}),
        json!({"kind": "release", "repository": full, "tag_name": "v2.0.0"}),
        json!({"kind": "ruleset", "repository": full, "name": "rules", "target": "branch",
               "enforcement": "active", "bypass_actors": [],
               "conditions": {"ref_name": {"include": ["~DEFAULT_BRANCH"], "exclude": []}},
               "rules": [{"type": "required_linear_history"}]}),
        json!({"kind": "environment", "repository": full, "name": "staging"}),
        json!({"kind": "repository_languages", "repository": full,
               "languages": {"Rust": 1200, "Shell": 40}}),
        json!({"kind": "team", "id": TEAM_ID, "org": "acme", "name": "Builders",
               "repositories": [{"repository": full, "permission": "write"}]}),
    ]
}

fn rows_of(server: &TestServer, repo_id: i64) -> Vec<(&'static str, usize)> {
    server
        .server
        .services()
        .store
        .view(|tx| {
            Ok(vec![
                ("issues", tx.table::<Issues>().in_repo(repo_id).count()),
                (
                    "check runs",
                    tx.table::<CheckRuns>().in_repo(repo_id).count(),
                ),
                ("statuses", tx.table::<Statuses>().in_repo(repo_id).count()),
                ("releases", tx.table::<Releases>().in_repo(repo_id).count()),
                ("rulesets", tx.table::<Rulesets>().in_repo(repo_id).count()),
                (
                    "environments",
                    tx.table::<Environments>().in_repo(repo_id).count(),
                ),
                (
                    "team grants",
                    tx.table::<Teams>()
                        .iter()
                        .flat_map(|t| t.repos.iter())
                        .filter(|r| r.repo_id == repo_id)
                        .count(),
                ),
                (
                    "repository side rows",
                    hubdouble_api_repos::kept_rows(tx, repo_id),
                ),
            ])
        })
        .unwrap_or_else(|e| panic!("{e:?}"))
}

#[tokio::test]
async fn deleting_a_repository_runs_the_deletion_subscribers_and_tells_the_organization_hook() {
    // Given a repository with rows of every feature, its own settings, languages and webhook,
    // an organization webhook, an App that subscribes to repository, and a token with
    // delete_repo
    let mut entries = doomed_rows();
    entries.extend(watcher());
    let server = start(entries).await;
    personal_token(&server, DELETER_TOKEN, ALICE_ID, &["repo", "delete_repo"]);
    organization_hook(&server, &["repository"]);
    let client = alice(&server);
    let settings = client
        .call_json(
            Method::PATCH,
            "repos/acme/doomed",
            &json!({"allow_update_branch": true}),
        )
        .await;
    assert_eq!(settings.status, StatusCode::OK, "{:?}", settings.body);
    let hook = client
        .post(
            "repos/acme/doomed/hooks",
            &json!({"name": "web", "events": ["repository"],
                    "config": {"url": server.receiver.url(), "content_type": "json",
                               "secret": WEBHOOK_SECRET}}),
        )
        .await;
    assert_eq!(hook.status, StatusCode::CREATED, "{:?}", hook.body);
    let before = rows_of(&server, DOOMED_REPO_ID);
    assert!(before.iter().all(|(_, count)| *count > 0), "{before:?}");
    let kept = rows_of(&server, PUBLIC_REPO_ID);

    // When the default token, which lacks delete_repo, and then the token with it delete it
    let unscoped = client.call(Method::DELETE, "repos/acme/doomed").await;
    let deleted = GoGithub::new(&server)
        .with_token(DELETER_TOKEN)
        .call(Method::DELETE, "repos/acme/doomed")
        .await;
    let gone = client.get("repos/acme/doomed").await;
    let got = deliveries(&server).await;

    // Then only the scoped token deletes it, and no table keeps a row of it
    assert_eq!(unscoped.status, StatusCode::FORBIDDEN);
    assert_eq!(unscoped.header("x-accepted-oauth-scopes"), "delete_repo");
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{:?}", deleted.body);
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    let after = rows_of(&server, DOOMED_REPO_ID);
    assert!(after.iter().all(|(_, count)| *count == 0), "{after:?}");
    assert_eq!(rows_of(&server, PUBLIC_REPO_ID), kept);

    // Then only the organization webhook hears deleted, with the repository as it was
    let targets: Vec<&str> = got
        .iter()
        .filter(|d| d.header("x-github-event") == "repository" && d.json()["action"] == "deleted")
        .map(|d| d.header("x-github-hook-installation-target-type"))
        .collect();
    assert_eq!(targets, ["organization"]);
    let payload = delivered(&got, "deleted");
    assert_eq!(payload["repository"]["full_name"], json!("acme/doomed"));
    assert_eq!(payload["repository"]["id"], json!(DOOMED_REPO_ID));
    assert_eq!(payload["sender"]["login"], json!("alice"));
}

#[tokio::test]
async fn a_member_without_admin_cannot_delete_a_repository() {
    // Given a member of the org with a token that holds delete_repo
    let server = start(Vec::new()).await;
    personal_token(&server, BOB_DELETER_TOKEN, BOB_ID, &["repo", "delete_repo"]);
    let bob = GoGithub::new(&server).with_token(BOB_DELETER_TOKEN);

    // When
    let refused = bob.call(Method::DELETE, "repos/acme/public").await;
    let read = bob.get("repos/acme/public").await;

    // Then
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(read.status, StatusCode::OK);
}

fn app_token(server: &TestServer, token: &str, kind: TokenKind, app: i64, installation: i64) {
    let now = server.clock.now();
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: token.to_owned(),
                kind,
                app_id: Some(app),
                installation_id: (kind == TokenKind::Installation).then_some(installation),
                user_id: (kind == TokenKind::User).then_some(ALICE_ID),
                repo_ids: None,
                permissions: std::collections::BTreeMap::new(),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: now,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("insert the token: {e:?}"));
}

fn app_on(
    id: i64,
    slug: &str,
    account: &str,
    permissions: &Value,
    selected: &[&str],
) -> [Value; 2] {
    [
        json!({"kind": "app", "id": id, "slug": slug, "owner": "acme",
               "public_key": APP_PUBLIC_KEY, "permissions": permissions, "events": []}),
        json!({"kind": "installation", "id": id + 1000, "app": slug, "account": account,
               "repositories": selected}),
    ]
}

#[tokio::test]
async fn an_app_creates_and_lists_repositories_of_a_user_only_within_its_installation() {
    // Given an App on the user's account with repository_creation, and one with metadata only
    let mut entries = app_on(
        4101,
        "creator",
        "alice",
        &json!({"repository_creation": "write"}),
        &[],
    )
    .to_vec();
    entries.extend(app_on(
        4102,
        "reader",
        "alice",
        &json!({"metadata": "read"}),
        &[],
    ));
    let server = start(entries).await;
    app_token(
        &server,
        "ghu_c4ea7040000000000000000000000000000000",
        TokenKind::User,
        4101,
        5101,
    );
    app_token(
        &server,
        "ghs_c4ea7040000000000000000000000000000000",
        TokenKind::Installation,
        4101,
        5101,
    );
    app_token(
        &server,
        "ghu_4ead040000000000000000000000000000000",
        TokenKind::User,
        4102,
        5102,
    );
    let as_token = |token: &str| GoGithub::new(&server).with_token(token);

    // When a user token of each App and the installation token of the first create one
    let granted = as_token("ghu_c4ea7040000000000000000000000000000000")
        .post("user/repos", &json!({"name": "by-user-token"}))
        .await;
    let installation = as_token("ghs_c4ea7040000000000000000000000000000000")
        .post("user/repos", &json!({"name": "by-installation"}))
        .await;
    let refused = as_token("ghu_4ead040000000000000000000000000000000")
        .post("user/repos", &json!({"name": "by-reader"}))
        .await;

    let own = as_token("ghu_c4ea7040000000000000000000000000000000")
        .get("user/repos")
        .await;

    // Then only the App with the grant creates, in the account of its installation
    assert_eq!(granted.status, StatusCode::CREATED, "{:?}", granted.body);
    assert_eq!(granted.json()["full_name"], json!("alice/by-user-token"));
    assert_eq!(
        installation.status,
        StatusCode::CREATED,
        "{:?}",
        installation.body
    );
    assert_eq!(
        installation.json()["full_name"],
        json!("alice/by-installation")
    );
    let listed: Vec<Value> = own
        .json()
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| r["full_name"].clone())
        .collect();
    assert_eq!(
        listed,
        [json!("alice/by-installation"), json!("alice/by-user-token")]
    );
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(
        refused
            .header("x-accepted-github-permissions")
            .contains("repository_creation=write")
    );
}

#[tokio::test]
async fn a_repository_that_an_installation_creates_joins_its_selected_repositories() {
    // Given an App with administration on selected repositories of the org, and a second
    // token of it that is limited to one of them
    let entries = app_on(
        4103,
        "builder",
        "acme",
        &json!({"administration": "write", "metadata": "read"}),
        &["public"],
    )
    .to_vec();
    let server = start(entries).await;
    app_token(
        &server,
        "ghs_b011de40000000000000000000000000000000",
        TokenKind::Installation,
        4103,
        5103,
    );
    app_token(&server, LIMITED_TOKEN, TokenKind::Installation, 4103, 5103);
    server
        .server
        .services()
        .store
        .update(|tx| {
            let token = tx
                .table::<Tokens>()
                .by_value(LIMITED_TOKEN)
                .cloned()
                .ok_or_else(hubdouble_model::ApiError::not_found)?;
            let mut limited = Token::clone(&token);
            limited.repo_ids = Some(vec![PUBLIC_REPO_ID]);
            tx.table_mut::<Tokens>().replace(limited)?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("limit the token: {e:?}"));
    let app = GoGithub::new(&server).with_token("ghs_b011de40000000000000000000000000000000");

    // When each token creates a private repository and reads it
    let created = app
        .post(
            "orgs/acme/repos",
            &json!({"name": "built", "private": true}),
        )
        .await;
    let read = app.get("repos/acme/built").await;
    let limited = GoGithub::new(&server).with_token(LIMITED_TOKEN);
    let narrow = limited
        .post(
            "orgs/acme/repos",
            &json!({"name": "narrow", "private": true}),
        )
        .await;
    let unreached = limited.get("repos/acme/narrow").await;

    // Then the installation covers the new repository, which has no collaborator, and the
    // limited token keeps the reach it was made with
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    assert_eq!(created.json()["allow_forking"], json!(false));
    assert_eq!(created.json()["merge_commit_title"], json!("MERGE_MESSAGE"));
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(narrow.status, StatusCode::CREATED, "{:?}", narrow.body);
    assert_eq!(unreached.status, StatusCode::NOT_FOUND);
    let id = created.json()["id"].as_i64().unwrap_or_default();
    let (selected, collaborators) = server
        .server
        .services()
        .store
        .view(|tx| {
            let selected = tx
                .table::<Installations>()
                .get(5103)
                .is_some_and(|i| i.repo_ids.contains(&id));
            let collaborators = tx.table::<Repos>().get(id).map(|r| r.collaborators.len());
            Ok((selected, collaborators))
        })
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert!(selected);
    assert_eq!(collaborators, Some(0));
}

#[tokio::test]
async fn a_repository_made_public_allows_forking_again() {
    // Given a private repository that forbids forks
    let server = start(Vec::new()).await;
    let client = alice(&server);
    let forbidden = patch(
        &client,
        "repos/acme/private",
        json!({"allow_forking": false}),
    )
    .await;

    // When it becomes public
    let public = patch(&client, "repos/acme/private", json!({"private": false})).await;

    // Then forking is allowed, as for every public repository
    assert_eq!(forbidden.json()["allow_forking"], json!(false));
    assert_eq!(public.json()["allow_forking"], json!(true));
}

#[tokio::test]
async fn an_internal_repository_is_seen_by_members_of_the_org_only() {
    // Given a team that only an owner of the org may see
    let server = start(vec![
        json!({"kind": "team", "id": TEAM_ID, "org": "acme", "name": "Hidden", "privacy": "secret"}),
    ])
    .await;
    let bob = GoGithub::new(&server).with_token(BOB_TOKEN);
    let carol = GoGithub::new(&server).with_token(CAROL_TOKEN);

    // When a member names the secret team, and then an owner creates an internal repository
    let secret_team = bob
        .post(
            "orgs/acme/repos",
            &json!({"name": "inside", "team_id": TEAM_ID}),
        )
        .await;
    let created = alice(&server)
        .post(
            "orgs/acme/repos",
            &json!({"name": "inside", "visibility": "internal"}),
        )
        .await;
    let member = bob.get("repos/acme/inside").await;
    let listed = bob.get("user/repos?affiliation=organization_member").await;
    let outsider = carol.get("repos/acme/inside").await;

    // Then the team is refused as an unknown one, and only members of the org see the repository
    assert_eq!(secret_team.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(field(&secret_team), json!("team_id"));
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    assert_eq!(created.json()["visibility"], json!("internal"));
    assert_eq!(created.json()["private"], json!(true));
    assert_eq!(member.status, StatusCode::OK);
    assert!(
        listed
            .json()
            .as_array()
            .into_iter()
            .flatten()
            .any(|r| r["full_name"] == "acme/inside")
    );
    assert_eq!(outsider.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_write_to_an_old_name_redirects_to_the_repository_by_id() {
    // Given a renamed repository and a token with delete_repo
    let server = start(Vec::new()).await;
    personal_token(&server, DELETER_TOKEN, ALICE_ID, &["repo", "delete_repo"]);
    let client = GoGithub::new(&server).with_token(DELETER_TOKEN);
    let renamed = patch(&client, "repos/acme/public", json!({"name": "prompts"})).await;
    assert_eq!(renamed.status, StatusCode::OK);
    let by_id = format!("repositories/{PUBLIC_REPO_ID}");

    // When an update goes to the old name, and the update and a delete follow its redirect
    let moved = patch(
        &client,
        "repos/acme/public",
        json!({"description": "moved"}),
    )
    .await;
    let updated = patch(&client, &by_id, json!({"description": "moved"})).await;
    let moved_delete = client.call(Method::DELETE, "repos/acme/public").await;
    let deleted = client.call(Method::DELETE, &by_id).await;
    let gone = client.get("repos/acme/prompts").await;

    // Then the redirect names the by-ID route, which takes both writes
    assert_eq!(moved.status, StatusCode::TEMPORARY_REDIRECT);
    assert!(moved.header("location").ends_with(&format!("/{by_id}")));
    assert_eq!(moved_delete.status, StatusCode::TEMPORARY_REDIRECT);
    assert!(
        moved_delete
            .header("location")
            .ends_with(&format!("/{by_id}"))
    );
    assert_eq!(updated.status, StatusCode::OK, "{:?}", updated.body);
    assert_eq!(updated.json()["description"], json!("moved"));
    assert_eq!(updated.json()["full_name"], json!("acme/prompts"));
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_public_repository_of_an_sso_org_takes_no_administration_without_sso() {
    // Given a public repository of an org that enforces SSO, and an owner's tokens without it
    let server = start(vec![json!({
        "kind": "repository", "owner": "acme-sso", "name": "open", "visibility": "public"
    })])
    .await;
    personal_token(&server, DELETER_TOKEN, ALICE_ID, &["repo", "delete_repo"]);
    let client = GoGithub::new(&server).with_token(DELETER_TOKEN);
    let required = format!("required; url={}/orgs/acme-sso/sso", server.base);

    // When the owner reads it, and then administers it
    let read = client.get("repos/acme-sso/open").await;
    let update = patch(&client, "repos/acme-sso/open", json!({"archived": "no"})).await;
    let topics = client
        .call_json(Method::PUT, "repos/acme-sso/open/topics", &json!({}))
        .await;
    let teams = client.get("repos/acme-sso/open/teams").await;
    let delete = client.call(Method::DELETE, "repos/acme-sso/open").await;

    // Then the read passes and each administration call asks for SSO, before it reads a body
    // that it would refuse
    assert_eq!(read.status, StatusCode::OK);
    for refused in [&update, &topics, &teams, &delete] {
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(refused.header("x-github-sso"), required);
    }

    // When SSO is recorded for the owner and the org
    server
        .server
        .services()
        .store
        .update(|tx| hubdouble_auth::record_sso(tx, ALICE_ID, SSO_ORG_ID))
        .unwrap_or_else(|e| panic!("{e:?}"));

    // Then
    let deleted = client.call(Method::DELETE, "repos/acme-sso/open").await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
}
