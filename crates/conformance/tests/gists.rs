use std::collections::BTreeMap;

use http::{HeaderMap, HeaderValue, Method, header};
use hubdouble_model::{ApiError, Timestamp, Token, TokenKind};
use hubdouble_store::{Accounts, Deleted, Tokens};
use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const ALICE_GIST: &str = "ghp_alice_with_the_gist_scope";
const BOB_GIST: &str = "ghp_bob_with_the_gist_scope";
const APP_WITHOUT_GISTS: &str = "ghu_alice_without_the_gists_permission";
const APP_WITH_GISTS: &str = "ghu_alice_with_the_gists_permission";
const GIST_APP_ID: i64 = 4050;
const SEEDED: &str = "aa5a315d61ae9438b18d0000000000aa";

async fn start() -> TestServer {
    let token = |user: &str, token: &str| json!({"kind": "token", "user": user, "token": token, "scopes": ["gist", "repo"]});
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(json!({"kind": "app", "id": GIST_APP_ID, "slug": "gist-app",
                   "owner": fixture::ORG, "public_key": fixture::APP_PUBLIC_KEY,
                   "permissions": {"gists": "write"}, "events": []}))
        .entry(token(fixture::ALICE, ALICE_GIST))
        .entry(token(fixture::BOB, BOB_GIST))
        .entry(
            json!({"kind": "gist", "id": SEEDED, "owner": fixture::BOB, "public": true,
                   "description": "seeded", "files": {"notes.md": "# Notes\n"},
                   "starred_by": [fixture::CAROL]}),
        )
        .start()
        .await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            for (token, app_id) in [
                (APP_WITHOUT_GISTS, fixture::APP_ID),
                (APP_WITH_GISTS, GIST_APP_ID),
            ] {
                let id = tx.next_id();
                tx.table_mut::<Tokens>().insert(Token {
                    id,
                    token: token.into(),
                    kind: TokenKind::User,
                    user_id: Some(fixture::ALICE_ID),
                    app_id: Some(app_id),
                    installation_id: None,
                    repo_ids: None,
                    permissions: BTreeMap::new(),
                    scopes: Vec::new(),
                    expires_at: None,
                    revoked: false,
                    owner_seeded: true,
                    created_at: Timestamp::SEED,
                })?;
            }
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));
    server
}

fn with(server: &TestServer, token: &str) -> GoGithub {
    GoGithub::new(server).with_token(token)
}

fn body(answer: &Answer, status: u16, what: &str) -> Value {
    assert_eq!(
        answer.status.as_u16(),
        status,
        "{what}: {}",
        String::from_utf8_lossy(&answer.body)
    );
    answer.json()
}

fn ids(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap_or_else(|| panic!("not a list: {list}"))
        .iter()
        .map(|g| g["id"].as_str().unwrap_or_default())
        .collect()
}

async fn create(client: &GoGithub, public: bool, files: Value) -> Value {
    let answer = client
        .post(
            "gists",
            &json!({"description": "example", "public": public, "files": files}),
        )
        .await;
    body(&answer, 201, "create")
}

fn id(gist: &Value) -> String {
    gist["id"].as_str().unwrap_or_default().to_owned()
}

#[tokio::test]
async fn a_user_creates_reads_updates_and_deletes_a_gist() {
    // Given alice with the gist scope
    let server = start().await;
    let alice = with(&server, ALICE_GIST);

    // When she creates a secret gist with two files
    let created = create(
        &alice,
        false,
        json!({"hello.rb": {"content": "puts 'hi'\nputs 'bye'\n"},
               "README.md": {"content": "# Hi\n"}}),
    )
    .await;
    let gist = id(&created);

    // Then GitHub's shape comes back: a 32-digit ID, the files with content, one revision
    assert_eq!(gist.len(), 32);
    assert!(gist.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(created["public"], false);
    assert_eq!(created["description"], "example");
    assert_eq!(created["owner"]["login"], fixture::ALICE);
    assert_eq!(created["user"], Value::Null);
    assert_eq!(created["comments"], 0);
    assert_eq!(created["forks"], json!([]));
    assert_eq!(created["truncated"], false);
    let api = format!("{}gists/{gist}", alice.base());
    assert_eq!(created["url"], api);
    assert_eq!(created["commits_url"], format!("{api}/commits"));
    let ruby = &created["files"]["hello.rb"];
    assert_eq!(ruby["filename"], "hello.rb");
    assert_eq!(ruby["type"], "application/x-ruby");
    assert_eq!(ruby["language"], "Ruby");
    assert_eq!(ruby["size"], 21);
    assert_eq!(ruby["content"], "puts 'hi'\nputs 'bye'\n");
    assert_eq!(ruby["encoding"], "utf-8");
    assert_eq!(ruby["truncated"], false);
    let history = created["history"].as_array().cloned().unwrap_or_default();
    assert_eq!(history.len(), 1);
    assert_eq!(
        history[0]["change_status"],
        json!({"total": 3, "additions": 3, "deletions": 0})
    );
    let first = history[0]["version"]
        .as_str()
        .unwrap_or_default()
        .to_owned();

    // And anyone reads it by its ID, and the read answers the same gist
    let anonymous = GoGithub::new(&server);
    let read = body(&anonymous.get(&format!("gists/{gist}")).await, 200, "get");
    assert_eq!(read, created);

    // When she changes a line, renames README.md and adds a file
    let changed = alice
        .call_json(
            Method::PATCH,
            &format!("gists/{gist}"),
            &json!({"description": "changed",
                    "files": {"hello.rb": {"content": "puts 'hi'\nputs 'later'\n"},
                              "README.md": {"filename": "NOTES.md"},
                              "new.txt": {"content": "new\n"}}}),
        )
        .await;
    let updated = body(&changed, 200, "update");

    // Then the gist has the new files and a second revision on top of the first
    let names: Vec<&String> = updated["files"]
        .as_object()
        .map_or_else(Vec::new, |f| f.keys().collect());
    assert_eq!(names, ["NOTES.md", "hello.rb", "new.txt"]);
    assert_eq!(updated["description"], "changed");
    let history = updated["history"].as_array().cloned().unwrap_or_default();
    assert_eq!(history.len(), 2);
    assert_eq!(history[1]["version"], first);
    assert_eq!(
        history[0]["change_status"],
        json!({"total": 3, "additions": 2, "deletions": 1})
    );

    // And the commit list and the first revision read the history
    let commits = body(
        &anonymous.get(&format!("gists/{gist}/commits")).await,
        200,
        "commits",
    );
    assert_eq!(commits, json!(history));
    let old = body(
        &anonymous.get(&format!("gists/{gist}/{first}")).await,
        200,
        "revision",
    );
    assert_eq!(old["url"], format!("{api}/{first}"));
    assert_eq!(old["files"], created["files"]);
    assert_eq!(old["history"].as_array().map(Vec::len), Some(1));

    // When she deletes it
    let deleted = alice.call(Method::DELETE, &format!("gists/{gist}")).await;

    // Then every read answers 404
    assert_eq!(deleted.status.as_u16(), 204);
    let gone = anonymous.get(&format!("gists/{gist}")).await;
    assert_eq!(gone.status.as_u16(), 404);
}

#[tokio::test]
async fn the_lists_show_secret_gists_only_to_their_owner() {
    // Given alice with a public and a secret gist, and bob's seeded public gist
    let server = start().await;
    let alice = with(&server, ALICE_GIST);
    let public = id(&create(&alice, true, json!({"a.txt": {"content": "a"}})).await);
    let secret = id(&create(&alice, false, json!({"b.txt": {"content": "b"}})).await);
    let anonymous = GoGithub::new(&server);
    let bob = with(&server, BOB_GIST);

    // When each lists gists
    let own = body(&alice.get("gists").await, 200, "own");
    let everyone = body(&anonymous.get("gists").await, 200, "anonymous");
    let listed = body(&anonymous.get("gists/public").await, 200, "public");
    let hers = body(&alice.get("users/alice/gists").await, 200, "hers");
    let seen = body(&bob.get("users/alice/gists").await, 200, "seen");

    // Then alice sees both of hers, newest first, and everyone else the public ones only
    assert_eq!(ids(&own), [secret.as_str(), public.as_str()]);
    assert_eq!(ids(&hers), [secret.as_str(), public.as_str()]);
    let second = alice.get("gists?per_page=1&page=2").await;
    let link = second.header("link").to_owned();
    assert_eq!(ids(&body(&second, 200, "page 2")), [public.as_str()]);
    assert!(link.contains("page=1>; rel=\"prev\""), "{link}");
    assert_eq!(ids(&seen), [public.as_str()]);
    assert_eq!(ids(&everyone), [public.as_str(), SEEDED]);
    assert_eq!(ids(&listed), [public.as_str(), SEEDED]);

    // And an edit of the older gist keeps the public lists newest created first, as live
    // anonymous gists and gists/public pages are ordered
    let edited = bob
        .call_json(
            Method::PATCH,
            &format!("gists/{SEEDED}"),
            &json!({"description": "edited"}),
        )
        .await;
    body(&edited, 200, "edit");
    let relisted = body(&anonymous.get("gists/public").await, 200, "public");
    assert_eq!(ids(&relisted), [public.as_str(), SEEDED]);

    // And a list item has no content, forks or history
    let item = &own[0];
    assert!(item.get("history").is_none());
    assert!(item["files"]["b.txt"].get("content").is_none());

    // And a since after every update lists nothing
    let later = body(
        &alice
            .get("users/alice/gists?since=2999-01-01T00:00:00Z")
            .await,
        200,
        "since",
    );
    assert_eq!(later, json!([]));

    // And the ghost user, who stands for deleted users, has an empty list, as live
    // users/ghost/gists answers
    let ghost = body(&anonymous.get("users/ghost/gists").await, 200, "ghost");
    assert_eq!(ghost, json!([]));

    // And a trailing encoded space after a login or a gist ID is dropped, as live
    // users/octocat%20/gists and gists/6cad326836d38bd3a7ae%20 answer
    let spaced = body(&anonymous.get("users/alice%20/gists").await, 200, "spaced");
    assert_eq!(ids(&spaced), [public.as_str()]);
    let read = anonymous.get(&format!("gists/{public}%20")).await;
    assert_eq!(body(&read, 200, "spaced id")["id"], public.as_str());
}

#[tokio::test]
async fn a_user_stars_and_unstars_a_gist() {
    // Given bob's seeded gist that carol starred
    let server = start().await;
    let alice = with(&server, ALICE_GIST);
    let star = format!("gists/{SEEDED}/star");

    // When alice checks, stars and checks again
    let before = alice.call(Method::GET, &star).await;
    let starred = alice.call(Method::PUT, &star).await;
    let after = alice.call(Method::GET, &star).await;
    let listed = body(&alice.get("gists/starred").await, 200, "starred");

    // Then the check answers 404 and then 204, and her starred list holds the gist
    assert_eq!(before.status.as_u16(), 404);
    assert_eq!(starred.status.as_u16(), 204);
    assert_eq!(after.status.as_u16(), 204);
    assert_eq!(ids(&listed), [SEEDED]);

    // When she unstars it
    let unstarred = alice.call(Method::DELETE, &star).await;

    // Then the check answers 404 and the list is empty, and an anonymous caller must sign in
    assert_eq!(unstarred.status.as_u16(), 204);
    assert_eq!(alice.call(Method::GET, &star).await.status.as_u16(), 404);
    assert_eq!(
        body(&alice.get("gists/starred").await, 200, "empty"),
        json!([])
    );
    let anonymous = GoGithub::new(&server);
    assert_eq!(anonymous.get("gists/starred").await.status.as_u16(), 401);
    assert_eq!(
        anonymous.call(Method::GET, &star).await.status.as_u16(),
        401
    );

    // And an anonymous caller with an Accept that GitHub does not serve must sign in first
    for path in ["gists/starred", star.as_str()] {
        let answer = anonymous
            .call_headers(Method::GET, path, headers(header::ACCEPT, "image/png"))
            .await;
        assert_eq!(answer.status.as_u16(), 401, "{path}");
    }
}

#[tokio::test]
async fn a_deleted_owner_takes_the_gist_and_its_stars_through_the_store() {
    // Given bob's seeded gist, which carol starred, and alice's star on it
    let server = start().await;
    let alice = with(&server, ALICE_GIST);
    let star = format!("gists/{SEEDED}/star");
    assert_eq!(alice.call(Method::PUT, &star).await.status.as_u16(), 204);

    // When the store deletes bob, as every deletion of a user goes through it
    server
        .server
        .services()
        .store
        .update(|tx| {
            let bob = tx
                .table::<Accounts>()
                .get(fixture::BOB_ID)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            tx.delete(&Deleted::Account(bob))
        })
        .unwrap_or_else(|e| panic!("delete bob: {e}"));

    // Then the gist is gone, and alice's starred list no longer holds it
    let gone = alice.get(&format!("gists/{SEEDED}")).await;
    assert_eq!(gone.status.as_u16(), 404);
    assert_eq!(
        body(&alice.get("gists/starred").await, 200, "starred"),
        json!([])
    );
}

#[tokio::test]
async fn only_the_owner_changes_a_gist() {
    // Given bob's seeded gist
    let server = start().await;
    let alice = with(&server, ALICE_GIST);
    let path = format!("gists/{SEEDED}");

    // When alice updates and deletes it
    let update = alice
        .call_json(Method::PATCH, &path, &json!({"description": "mine"}))
        .await;
    let delete = alice.call(Method::DELETE, &path).await;

    // Then both answer 404, as GitHub hides another user's gist from a write
    assert_eq!(update.status.as_u16(), 404);
    assert_eq!(delete.status.as_u16(), 404);
    let read = body(&alice.get(&path).await, 200, "get");
    assert_eq!(read["description"], "seeded");
}

#[tokio::test]
async fn a_token_without_the_gist_scope_or_the_gists_permission_cannot_write() {
    // Given alice's fixture token without the gist scope, and a user token of an App without
    // the gists permission
    let server = start().await;
    let scopeless = with(&server, fixture::ALICE_TOKEN);
    let denied = with(&server, APP_WITHOUT_GISTS);
    let star = format!("gists/{SEEDED}/star");
    let path = format!("gists/{SEEDED}");
    let files = json!({"files": {"a.txt": {"content": "a"}}});

    // When the classic token creates a gist
    let created = scopeless.post("gists", &files).await;

    // Then GitHub answers 404, as it answers a token without the gist scope
    assert_eq!(created.status.as_u16(), 404);

    // When the App's user token calls each write
    let answers = [
        denied.post("gists", &files).await,
        denied.call_json(Method::PATCH, &path, &files).await,
        denied.call(Method::DELETE, &path).await,
        denied.call(Method::PUT, &star).await,
        denied.call(Method::DELETE, &star).await,
    ];

    // Then each answers 403 and names the permission
    for answer in &answers {
        assert_eq!(answer.status.as_u16(), 403);
        assert_eq!(
            answer.header("x-accepted-github-permissions"),
            "gists=write"
        );
    }

    // And a user token of an App with the permission creates a gist
    let allowed = with(&server, APP_WITH_GISTS);
    let created = allowed.post("gists", &files).await;
    assert_eq!(created.status.as_u16(), 201);
}

#[tokio::test]
async fn invalid_input_answers_422() {
    // Given alice and bob's seeded gist
    let server = start().await;
    let alice = with(&server, ALICE_GIST);
    let anonymous = GoGithub::new(&server);

    // When she creates a gist whose only file is blank, empties one of hers, reads an unknown
    // revision and lists with a since that is no time
    let blank = alice
        .post("gists", &json!({"files": {"a.txt": {"content": "  "}}}))
        .await;
    let gist = id(&create(&alice, true, json!({"a.txt": {"content": "a"}})).await);
    let emptied = alice
        .call_json(
            Method::PATCH,
            &format!("gists/{gist}"),
            &json!({"files": {"a.txt": null}}),
        )
        .await;
    let revision = anonymous.get(&format!("gists/{SEEDED}/zzz")).await;
    let public = anonymous.get("gists/public?since=garbage").await;
    let users = anonymous.get("users/bob/gists?since=garbage").await;
    let listed = anonymous
        .get("gists/public?since%5B%5D=2020-01-01T00:00:00Z")
        .await;

    // Then each answers 422, a missing file names the files field of the gist, and a since in
    // brackets is no time, as live gists/public?since[]=... answers
    for answer in [&blank, &emptied, &revision, &public, &users, &listed] {
        assert_eq!(answer.status.as_u16(), 422);
    }
    for answer in [&public, &users, &listed] {
        assert_eq!(
            answer.json()["documentation_url"],
            "https://docs.github.com/v3/gists/#parameters"
        );
    }
    assert_eq!(
        blank.json()["errors"],
        json!([{"resource": "Gist", "code": "missing_field", "field": "files"}])
    );
    assert_eq!(emptied.json()["errors"], blank.json()["errors"]);

    // And a since of spaces is no filter, and a page past the public limit is refused before
    // a since that is no time, as live GitHub answers both
    let spaces = anonymous.get("gists/public?since=%20").await;
    assert_eq!(
        body(&spaces, 200, "spaces").as_array().map(Vec::len),
        Some(2)
    );
    let past = anonymous
        .get("gists/public?per_page=100&page=31&since=bad")
        .await;
    assert_eq!(past.status.as_u16(), 422);
    assert_eq!(
        past.json()["documentation_url"],
        "https://docs.github.com/v3/#pagination"
    );
    let both = anonymous
        .get("users/bob/gists?per_page=100&page=9223372036854775807&since=bad")
        .await;
    assert_eq!(both.status.as_u16(), 422);
    assert_eq!(
        both.json()["documentation_url"],
        "https://docs.github.com/v3/gists/#parameters"
    );

    // And content that is not a string answers 422 and deletes nothing
    let typed = alice
        .call_json(
            Method::PATCH,
            &format!("gists/{gist}"),
            &json!({"files": {"a.txt": {"content": 42}}}),
        )
        .await;
    assert_eq!(typed.status.as_u16(), 422);
    let kept = body(&alice.get(&format!("gists/{gist}")).await, 200, "get");
    assert_eq!(kept["files"]["a.txt"]["content"], "a");

    // And a create without files answers 422 without field errors, as the request schema
    // refuses a missing required property
    let unsupplied = alice.post("gists", &json!({"description": "x"})).await;
    assert_eq!(unsupplied.status.as_u16(), 422);
    assert!(unsupplied.json().get("errors").is_none());

    // And a description or content of another type answers 422 and changes nothing
    for change in [
        json!({"description": 42}),
        json!({"description": null}),
        json!({"files": {"a.txt": {"content": null}}}),
    ] {
        let refused = alice
            .call_json(Method::PATCH, &format!("gists/{gist}"), &change)
            .await;
        assert_eq!(refused.status.as_u16(), 422, "{change}");
    }
    let kept = body(&alice.get(&format!("gists/{gist}")).await, 200, "get");
    assert_eq!(kept["description"], "example");
    assert_eq!(kept["history"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn a_gist_answers_its_30_newest_revisions_and_lists_every_one() {
    // Given alice's gist
    let server = start().await;
    let alice = with(&server, ALICE_GIST);
    let gist = id(&create(&alice, true, json!({"a.txt": {"content": "0"}})).await);

    // When she updates its file 31 times
    for n in 1..=31 {
        let answer = alice
            .call_json(
                Method::PATCH,
                &format!("gists/{gist}"),
                &json!({"files": {"a.txt": {"content": n.to_string()}}}),
            )
            .await;
        body(&answer, 200, "update");
    }

    // Then the gist holds the 30 newest of its 32 revisions, and the commit list pages through
    // all of them
    let read = body(&alice.get(&format!("gists/{gist}")).await, 200, "get");
    let history = read["history"].as_array().cloned().unwrap_or_default();
    assert_eq!(history.len(), 30);
    let commits = body(
        &alice
            .get(&format!("gists/{gist}/commits?per_page=100"))
            .await,
        200,
        "commits",
    );
    let commits = commits.as_array().cloned().unwrap_or_default();
    assert_eq!(commits.len(), 32);
    assert_eq!(history[..], commits[..30]);

    // And only the 10 newest revisions count their lines, as live
    // gists/968220c97e8da1d047a9a480fa432e54/commits answers
    assert_eq!(
        commits[9]["change_status"],
        json!({"total": 2, "additions": 1, "deletions": 1})
    );
    assert_eq!(commits[10]["change_status"], json!({}));
    assert_eq!(commits[31]["change_status"], json!({}));

    // And a full page links the next one and no last, as live
    // gists/6cad326836d38bd3a7ae/commits?per_page=1 links page 2 after its only commit
    let full = alice
        .get(&format!("gists/{gist}/commits?per_page=16&page=2"))
        .await;
    let link = full.header("link").to_owned();
    assert_eq!(body(&full, 200, "page").as_array().map(Vec::len), Some(16));
    let rels: Vec<&str> = link
        .split(", ")
        .filter_map(|l| l.split("rel=\"").nth(1))
        .map(|r| r.trim_end_matches('"'))
        .collect();
    assert_eq!(rels, ["next", "first", "prev"], "{link}");
    assert!(link.contains("page=3>; rel=\"next\""), "{link}");
    assert!(link.contains("page=1>; rel=\"prev\""), "{link}");
    assert!(!link.contains("rel=\"last\""), "{link}");

    // And a page past the last links prev and last to the last page, as plan section 4.7 asks
    let past = alice
        .get(&format!("gists/{gist}/commits?per_page=16&page=9"))
        .await;
    let link = past.header("link").to_owned();
    assert_eq!(body(&past, 200, "past"), json!([]));
    assert!(link.contains("page=2>; rel=\"prev\""), "{link}");
    assert!(link.contains("page=2>; rel=\"last\""), "{link}");

    // And a missing gist's commit list links the docs of that operation
    let missing = alice
        .get("gists/00000000000000000000000000000000/commits")
        .await;
    assert_eq!(missing.status.as_u16(), 404);
    assert!(
        missing.json()["documentation_url"]
            .as_str()
            .is_some_and(|d| d.ends_with("#list-gist-commits"))
    );
}

#[tokio::test]
async fn the_shapes_of_since_follow_the_order_github_reads_them_in() {
    // Given the seeded server and an anonymous caller
    let server = start().await;
    let anonymous = GoGithub::new(&server);

    // When a plain since follows a bracketed one, or a bracketed one follows a plain one
    let later = anonymous
        .get("gists/public?since%5B%5D=bad&since=2026-01-01T00:00:00Z")
        .await;
    let earlier = anonymous
        .get("gists/public?since=2026-01-01T00:00:00Z&since%5B%5D=bad")
        .await;

    // Then the plain one wins, and the other order is a malformed request, as live
    // gists/public answers both orders
    assert_eq!(later.status.as_u16(), 200);
    assert_eq!(earlier.status.as_u16(), 400);

    // And a since list beside a since map is malformed in either order, before the page limit
    // and before the user lookup
    for path in [
        "gists/public?since%5B%5D=a&since%5Bkey%5D=b",
        "gists/public?since%5Bkey%5D=b&since%5B%5D=a",
        "gists/public?since%5B%5D=a&since%5Bkey%5D=b&per_page=100&page=31",
        "users/nobody-at-all/gists?since=2026-01-01T00:00:00Z&since%5B%5D=bad",
        "gists/public?since%5Ba%5D=1&since%5Ba%5D%5Bb%5D=2",
        "gists/public?since%5B%5D%5Ba%5D=1&since%5Bkey%5D=2",
        "gists/public?since%5B%5D%5Ba%5D=1&since%5B%5D%5Ba%5D%5Bb%5D=2",
        "gists/public?foo%5B%5D%5Ba%5D=1&foo%5B%5D%5Ba%5D%5Bb%5D=2",
    ] {
        assert_eq!(anonymous.get(path).await.status.as_u16(), 400, "{path}");
    }

    // And an unclosed bracket names another parameter, and a list of maps is no time, as
    // live gists/public answers 200 and 422 there
    for (path, status) in [
        ("gists/public?since%5B=bad", 200),
        ("gists/public?since=2026-01-01T00:00:00Z&since%5B=bad", 200),
        ("gists/public?since%5B%5D=a&since%5B%5D%5Bb%5D=c", 422),
        ("gists/public?since%5B%5D%5Bb%5D=c&since%5B%5D=a", 422),
    ] {
        assert_eq!(anonymous.get(path).await.status.as_u16(), status, "{path}");
    }

    // And a stray bracket on a top-level name makes another parameter, as live gists/public
    // answers 200, 200 and 422 there
    for (path, status) in [
        ("gists/public?since%5D=bad", 200),
        ("gists/public?%5Bsince%5D=bad", 200),
        (
            "gists/public?since%5Ba%5D=1&since%5D=2026-01-01T00:00:00Z",
            422,
        ),
    ] {
        assert_eq!(anonymous.get(path).await.status.as_u16(), status, "{path}");
    }
}

#[tokio::test]
async fn a_malformed_query_answers_400_on_every_gist_route() {
    // Given the seeded server, an anonymous caller and bob, who starred nothing
    let server = start().await;
    let anonymous = GoGithub::new(&server);
    let bob = with(&server, BOB_GIST);
    let deep = |levels: usize| format!("x{}=1", "%5Ba%5D".repeat(levels));

    // When the query nests 31 and 32 levels deep, or holds a list beside a map
    let shallow = anonymous.get(&format!("gists/public?{}", deep(31))).await;
    let too_deep = anonymous.get(&format!("gists/public?{}", deep(32))).await;
    let clash = "foo%5B%5D=a&foo%5Bb%5D=c";
    let get = anonymous.get(&format!("gists/{SEEDED}?{clash}")).await;
    let commits = anonymous
        .get(&format!("gists/{SEEDED}/commits?{clash}"))
        .await;
    let starred = bob.get(&format!("gists/{SEEDED}/star?{clash}")).await;

    // Then 32 levels pass Rack's depth limit, and every gist route answers 400 to the clash,
    // as live GitHub answers gists/public, a gist and its commits
    assert_eq!(shallow.status.as_u16(), 200);
    assert_eq!(too_deep.status.as_u16(), 400);
    assert_eq!(get.status.as_u16(), 400);
    assert_eq!(commits.status.as_u16(), 400);
    assert_eq!(starred.status.as_u16(), 400);
}

fn headers(name: header::HeaderName, value: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(name, HeaderValue::from_static(value));
    headers
}

#[tokio::test]
async fn a_read_takes_any_case_base64_and_if_modified_since() {
    // Given bob's seeded gist, last updated at the seed time
    let server = start().await;
    let anonymous = GoGithub::new(&server);
    let upper = SEEDED.to_ascii_uppercase();

    // When it is read by its ID in upper case, in base64, and with a later If-Modified-Since
    let read = anonymous.get(&format!("gists/{upper}")).await;
    let encoded = anonymous
        .call_headers(
            Method::GET,
            &format!("gists/{SEEDED}"),
            headers(header::ACCEPT, "application/vnd.github.base64+json"),
        )
        .await;
    let unchanged = anonymous
        .call_headers(
            Method::GET,
            &format!("gists/{SEEDED}"),
            headers(header::IF_MODIFIED_SINCE, "Fri, 01 Jan 2027 00:00:00 GMT"),
        )
        .await;

    // Then the ID is the canonical one, the content comes in base64, and the read answers 304
    assert_eq!(body(&read, 200, "upper")["id"], SEEDED);
    let file = &body(&encoded, 200, "base64")["files"]["notes.md"];
    assert_eq!(file["encoding"], "base64");
    assert_eq!(file["content"], "IyBOb3Rlcwo=\n");
    assert_eq!(unchanged.status.as_u16(), 304);
}

#[tokio::test]
async fn the_newer_api_version_leaves_out_forks_and_history_and_an_unknown_kind_has_no_language() {
    // Given alice's gist with a log file, a kind that names no language
    let server = start().await;
    let alice = with(&server, ALICE_GIST);
    let gist = id(&create(&alice, true, json!({"run.log": {"content": "ok\n"}})).await);

    // When it is read under each API version and listed
    let older = alice.get(&format!("gists/{gist}")).await;
    let newer = alice
        .call_headers(
            Method::GET,
            &format!("gists/{gist}"),
            headers(
                header::HeaderName::from_static("x-github-api-version"),
                "2026-03-10",
            ),
        )
        .await;
    let listed = body(&alice.get("gists").await, 200, "list");

    // Then 2026-03-10 has no forks and no history, as live answers that version, and the log
    // file has a null language in each form
    let older = body(&older, 200, "older");
    let newer = body(&newer, 200, "newer");
    assert!(older.get("history").is_some() && older.get("forks").is_some());
    assert!(newer.get("history").is_none() && newer.get("forks").is_none());
    assert_eq!(older["files"]["run.log"]["language"], Value::Null);
    assert_eq!(listed[0]["files"]["run.log"]["language"], Value::Null);
}

#[tokio::test]
async fn every_gist_list_keeps_a_null_user_under_each_api_version() {
    // Given alice's public gist, and bob's seeded gist that alice starred
    let server = start().await;
    let alice = with(&server, ALICE_GIST);
    let gist = id(&create(&alice, true, json!({"a.txt": {"content": "a\n"}})).await);
    let star = format!("gists/{SEEDED}/star");
    assert_eq!(alice.call(Method::PUT, &star).await.status.as_u16(), 204);
    let version = header::HeaderName::from_static("x-github-api-version");

    // When each list and the gist are read under each API version
    for api in ["2022-11-28", "2026-03-10"] {
        for path in [
            "gists".to_owned(),
            "gists/public".to_owned(),
            format!("users/{}/gists", fixture::ALICE),
            "gists/starred".to_owned(),
            format!("gists/{gist}"),
        ] {
            let answer = alice
                .call_headers(Method::GET, &path, headers(version.clone(), api))
                .await;
            let read = body(&answer, 200, &path);
            let items = read.as_array().cloned().unwrap_or_else(|| vec![read]);

            // Then each item holds user as null, and a list item has no forks and no history,
            // as live gists/public, users/octocat/gists and gists/starred answer under both
            // versions with X-GitHub-Api-Version-Selected naming the one asked (2026-12-05)
            assert!(!items.is_empty(), "{api} {path}");
            for item in &items {
                assert_eq!(item.get("user"), Some(&Value::Null), "{api} {path}");
                if path != format!("gists/{gist}") {
                    assert!(item.get("forks").is_none(), "{api} {path}");
                    assert!(item.get("history").is_none(), "{api} {path}");
                }
            }
        }
    }
}

#[tokio::test]
async fn a_file_past_the_content_budget_has_no_content_and_no_language() {
    // Given alice's gist whose first file passes 900 KiB, and a Python file after it
    let server = start().await;
    let alice = with(&server, ALICE_GIST);
    let big = "x".repeat(950 * 1024);
    let gist = id(&create(
        &alice,
        true,
        json!({"a.json": {"content": big}, "b.py": {"content": "print(1)\n"}}),
    )
    .await);

    // When it is read and listed
    let read = body(&alice.get(&format!("gists/{gist}")).await, 200, "get");
    let listed = body(&alice.get("gists").await, 200, "list");

    // Then the first file is cut, and the Python file has no content and no language, as live
    // gists/2909a08b3efd0c48b7e1ef2b78a8ee1f answers
    let first = &read["files"]["a.json"];
    assert_eq!(first["truncated"], true);
    assert_eq!(first["content"].as_str().map(str::len), Some(900 * 1024));
    assert_eq!(first["language"], "JSON");
    let python = &read["files"]["b.py"];
    assert_eq!(python["content"], "");
    assert_eq!(python["truncated"], true);
    assert_eq!(python["language"], Value::Null);
    assert_eq!(listed[0]["files"]["b.py"]["language"], Value::Null);
}

#[tokio::test]
async fn a_token_without_the_gist_scope_lists_no_secret_gist_and_a_missing_gist_has_no_star() {
    // Given alice with a secret gist that she starred, and her fixture token without the gist
    // scope
    let server = start().await;
    let alice = with(&server, ALICE_GIST);
    let secret = id(&create(&alice, false, json!({"b.txt": {"content": "b"}})).await);
    let starred = alice
        .call(Method::PUT, &format!("gists/{secret}/star"))
        .await;
    assert_eq!(starred.status.as_u16(), 204);
    let scopeless = with(&server, fixture::ALICE_TOKEN);

    // When that token lists her gists and her stars, and checks the star of a gist that does not
    // exist
    let own = body(&scopeless.get("gists").await, 200, "own");
    let hers = body(&scopeless.get("users/alice/gists").await, 200, "hers");
    let stars = body(&scopeless.get("gists/starred").await, 200, "starred");
    let checked = scopeless
        .call(Method::GET, &format!("gists/{secret}/star"))
        .await;
    assert_eq!(checked.status.as_u16(), 404);
    let missing = scopeless
        .call(Method::GET, "gists/00000000000000000000000000000000/star")
        .await;

    // Then no list holds the secret gist, the gist reads by its ID, and the check is 404
    assert_eq!(own, json!([]));
    assert_eq!(hers, json!([]));
    assert_eq!(stars, json!([]));
    let read = scopeless.get(&format!("gists/{secret}")).await;
    assert_eq!(body(&read, 200, "get")["id"], secret.as_str());
    assert_eq!(missing.status.as_u16(), 404);
    assert!(missing.json()["message"].is_string());
}
