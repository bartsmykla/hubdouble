use std::collections::BTreeMap;

use http::Method;
use hubdouble_model::{Timestamp, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const ED25519: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJvv7CP118ZAVxPx9KlT6xdxEhBUZTF8l5kPvIgozsDe";
const ECDSA: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBOHjVV/qJhfw5SpRXZPG6QpVJLpQRoZ7++rQR9W3GYsKrcT/74gSNK/SPFCni4yne4j9Iy2oN4O18ijCN/V6i0o=";
const RSA: &str = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQCq41VdURpKU1/JrreGFvZutJHU/maU+S2miA+R0nqd31d/rW9IOVcDLzLKun3m+/76/p8MFmPfRXqpaNpVEMklX7U+2qxw/fFQBbuVA3vb+Aq1vBZGG6RW2NmbB84vO6nFJQWzPFCyRVIMWv0k8tnjUkbcaoiXF9TDrXs/EHFKGSA3/R11wnadwxOZonAMvPbxUWE385/w7HJWeo2P6UAVx15Mrg9RvINHHiTEYi0B8EP8I/imrpnGgLiBLwRdgdQc+bUsXGSYeKuHzfmIN4HiKG3eikDmKntZ+wqy/GYPB9J6dp6ORq922qiUFrxLUPQZslFVu6xH3KTphih6QVFZ";

const ALICE_ADMIN: &str = "ghp_alice_with_the_key_admin_scopes";
const ALICE_WRITE: &str = "ghp_alice_with_the_key_write_scopes";
const ALICE_READ: &str = "ghp_alice_with_the_key_read_scopes";
const BOB_ADMIN: &str = "ghp_bob_with_the_key_admin_scopes";
const CAROL_ADMIN: &str = "ghp_carol_with_the_key_admin_scopes";
const APP_WITHOUT_KEY_PERMISSIONS: &str = "ghu_alice_without_key_permissions";
const APP_WITH_KEY_PERMISSIONS: &str = "ghu_alice_with_key_permissions";
const KEY_APP_ID: i64 = 4030;

const ACCESS: &str = "user/keys";
const SIGNING: &str = "user/ssh_signing_keys";

async fn start() -> TestServer {
    let token = |user: &str, token: &str, level: &str| {
        json!({"kind": "token", "user": user, "token": token,
               "scopes": [format!("{level}:public_key"), format!("{level}:ssh_signing_key")]})
    };
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(json!({"kind": "app", "id": KEY_APP_ID, "slug": "key-app",
                   "owner": fixture::ORG, "public_key": fixture::APP_PUBLIC_KEY,
                   "permissions": {"git_ssh_keys": "write",
                                   "git_signing_ssh_public_keys": "write"},
                   "events": []}))
        .entry(token(fixture::ALICE, ALICE_ADMIN, "admin"))
        .entry(token(fixture::ALICE, ALICE_WRITE, "write"))
        .entry(token(fixture::ALICE, ALICE_READ, "read"))
        .entry(token(fixture::BOB, BOB_ADMIN, "admin"))
        .entry(token(fixture::CAROL, CAROL_ADMIN, "admin"))
        .start()
        .await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            for (token, app_id) in [
                (APP_WITHOUT_KEY_PERMISSIONS, fixture::APP_ID),
                (APP_WITH_KEY_PERMISSIONS, KEY_APP_ID),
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

async fn status(client: &GoGithub, method: Method, path: &str) -> u16 {
    client.call(method, path).await.status.as_u16()
}

fn keys(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap_or_else(|| panic!("not a list: {list}"))
        .iter()
        .map(|k| k["key"].as_str().unwrap_or_default())
        .collect()
}

async fn add(client: &GoGithub, path: &str, title: &str, key: &str) -> Value {
    let answer = client
        .post(path, &json!({"title": title, "key": key}))
        .await;
    body(&answer, 201, "add")
}

fn refusal(answer: &Answer) -> (u16, Value) {
    (answer.status.as_u16(), answer.json()["errors"][0].clone())
}

#[tokio::test]
async fn a_user_adds_reads_and_deletes_a_public_key() {
    // Given alice with no keys
    let server = start().await;
    let alice = with(&server, ALICE_ADMIN);
    assert_eq!(body(&alice.get(ACCESS).await, 200, "list"), json!([]));

    // When she adds a key as ssh-keygen writes it, with its comment
    let created = alice
        .post(
            ACCESS,
            &json!({"title": "laptop", "key": format!("{ED25519} alice@laptop\n")}),
        )
        .await;

    // Then the key is stored without the comment, verified and not read-only
    let key = body(&created, 201, "create");
    let id = key["id"].as_i64().unwrap_or_else(|| panic!("{key}"));
    assert_eq!(key["key"], ED25519);
    assert_eq!(key["title"], "laptop");
    assert_eq!(key["verified"], true);
    assert_eq!(key["read_only"], false);
    assert_eq!(key["last_used"], Value::Null);
    assert_eq!(key["url"], format!("{}user/keys/{id}", alice.base()));

    // And she reads it alone and in her list
    let read = body(&alice.get(&format!("{ACCESS}/{id}")).await, 200, "get");
    assert_eq!(read, key);
    assert_eq!(body(&alice.get(ACCESS).await, 200, "list"), json!([key]));

    // And anyone reads its ID and key, without its title, in her public list
    let public = body(
        &GoGithub::new(&server).get("users/alice/keys").await,
        200,
        "public",
    );
    assert_eq!(
        public,
        json!([{"id": id, "key": ED25519, "created_at": key["created_at"],
                "last_used": null}])
    );

    // When she deletes it
    let path = format!("{ACCESS}/{id}");
    assert_eq!(status(&alice, Method::DELETE, &path).await, 204);

    // Then it is gone from every read, and a second delete finds nothing
    assert_eq!(status(&alice, Method::GET, &path).await, 404);
    assert_eq!(status(&alice, Method::DELETE, &path).await, 404);
    assert_eq!(body(&alice.get(ACCESS).await, 200, "list"), json!([]));
    assert_eq!(
        body(&alice.get("users/alice/keys").await, 200, "public"),
        json!([])
    );
}

#[tokio::test]
async fn a_user_holds_keys_of_each_algorithm_in_the_order_they_were_added() {
    // Given alice
    let server = start().await;
    let alice = with(&server, ALICE_ADMIN);

    // When she adds an ECDSA, an RSA and an Ed25519 key
    for (title, key) in [("a", ECDSA), ("b", RSA), ("c", ED25519)] {
        add(&alice, ACCESS, title, key).await;
    }

    // Then her list holds them in that order, and pages through them
    let list = body(&alice.get(ACCESS).await, 200, "list");
    assert_eq!(keys(&list), [ECDSA, RSA, ED25519]);
    let second = alice.get("user/keys?per_page=1&page=2").await;
    assert_eq!(keys(&body(&second, 200, "page")), [RSA]);
    assert!(second.header("link").contains("rel=\"next\""));
    let public = alice.get("users/alice/keys?per_page=2").await;
    assert_eq!(keys(&body(&public, 200, "public")), [ECDSA, RSA]);
}

#[tokio::test]
async fn a_key_that_is_not_valid_is_refused_with_422() {
    // Given alice
    let server = start().await;
    let alice = with(&server, ALICE_ADMIN);
    let cut = &ED25519[..ED25519.len() - 6];
    let private = "-----BEGIN OPENSSH PRIVATE KEY-----";
    let dsa = "ssh-dss AAAAB3NzaC1kc3MAAAABAQAAAAEBAAAAAQEAAAABAQ==";

    for path in [ACCESS, SIGNING] {
        for text in ["not a key", cut, private, dsa, ""] {
            // When she sends a text that is no public key GitHub takes
            let answer = alice.post(path, &json!({"title": "t", "key": text})).await;

            // Then GitHub refuses the key field
            let (status, error) = refusal(&answer);
            assert_eq!(status, 422, "{path} {text}");
            assert_eq!(error["field"], "key", "{path} {text}");
            assert_eq!(error["code"], "custom", "{path} {text}");
        }

        // When she sends no key, a key that is no string, or no object
        let missing = alice.post(path, &json!({"title": "t"})).await;
        let number = alice.post(path, &json!({"key": 7})).await;
        let list = alice.post(path, &json!([ED25519])).await;

        // Then each is refused, and she holds no key
        assert_eq!(missing.status.as_u16(), 422, "{path}");
        assert_eq!(number.status.as_u16(), 422, "{path}");
        assert_eq!(list.status.as_u16(), 422, "{path}");
        assert_eq!(body(&alice.get(path).await, 200, "list"), json!([]));
    }
}

#[tokio::test]
async fn a_key_that_is_already_in_use_is_refused_with_422() {
    // Given alice holds a key for access and another for signing
    let server = start().await;
    let alice = with(&server, ALICE_ADMIN);
    let bob = with(&server, BOB_ADMIN);
    add(&alice, ACCESS, "laptop", ED25519).await;
    add(&alice, SIGNING, "laptop", ECDSA).await;

    for (path, key) in [(ACCESS, ED25519), (SIGNING, ECDSA)] {
        // When she adds it again with another comment, and bob adds it
        let again = alice
            .post(
                path,
                &json!({"title": "again", "key": format!("{key} other")}),
            )
            .await;
        let taken = bob.post(path, &json!({"title": "mine", "key": key})).await;

        // Then both are refused on the key field, and bob holds no key
        for answer in [&again, &taken] {
            let (status, error) = refusal(answer);
            assert_eq!(status, 422, "{path}");
            assert_eq!(error["field"], "key", "{path}");
            assert_eq!(error["code"], "custom", "{path}");
        }
        assert_eq!(body(&bob.get(path).await, 200, "list"), json!([]));
    }

    // When alice deletes her access key
    let id = body(&alice.get(ACCESS).await, 200, "list")[0]["id"].clone();
    let deleted = status(&alice, Method::DELETE, &format!("{ACCESS}/{id}")).await;
    assert_eq!(deleted, 204);

    // Then bob can add it
    assert_eq!(add(&bob, ACCESS, "mine", ED25519).await["key"], ED25519);
}

#[tokio::test]
async fn a_user_adds_reads_and_deletes_a_signing_key() {
    // Given alice, who holds a key for access
    let server = start().await;
    let alice = with(&server, ALICE_ADMIN);
    add(&alice, ACCESS, "laptop", ED25519).await;

    // When she adds the same key for signing
    let created = alice
        .post(
            SIGNING,
            &json!({"title": "signing", "key": format!("{ED25519} alice@laptop")}),
        )
        .await;

    // Then it is a signing key with its own ID, and its time has milliseconds, as live
    // `users/{username}/ssh_signing_keys` writes it (2026-12-01)
    let key = body(&created, 201, "create");
    let id = key["id"].as_i64().unwrap_or_else(|| panic!("{key}"));
    assert_eq!(key["key"], ED25519);
    assert_eq!(key["title"], "signing");
    let created_at = key["created_at"].as_str().unwrap_or_default();
    assert_eq!(created_at.rsplit_once('.').map(|(_, ms)| ms), Some("000Z"));
    assert!(key.get("url").is_none(), "{key}");
    let access = body(&alice.get(ACCESS).await, 200, "access");
    assert_ne!(access[0]["id"], key["id"]);

    // And she and anyone else read it with its title
    let path = format!("{SIGNING}/{id}");
    assert_eq!(body(&alice.get(&path).await, 200, "get"), key);
    assert_eq!(body(&alice.get(SIGNING).await, 200, "list"), json!([key]));
    let public = GoGithub::new(&server)
        .get("users/alice/ssh_signing_keys")
        .await;
    assert_eq!(body(&public, 200, "public"), json!([key]));

    // And the access key route does not find it
    let other = format!("{ACCESS}/{id}");
    assert_eq!(status(&alice, Method::GET, &other).await, 404);
    assert_eq!(status(&alice, Method::DELETE, &other).await, 404);

    // When she deletes it
    assert_eq!(status(&alice, Method::DELETE, &path).await, 204);

    // Then it is gone, and her access key stays
    assert_eq!(status(&alice, Method::GET, &path).await, 404);
    assert_eq!(status(&alice, Method::DELETE, &path).await, 404);
    assert_eq!(body(&alice.get(SIGNING).await, 200, "list"), json!([]));
    assert_eq!(
        keys(&body(&alice.get(ACCESS).await, 200, "access")),
        [ED25519]
    );
}

#[tokio::test]
async fn a_key_without_a_title_takes_its_comment() {
    // Given alice
    let server = start().await;
    let alice = with(&server, ALICE_ADMIN);

    // When she adds keys without a title, one with a comment and one without
    let commented = alice
        .post(ACCESS, &json!({"key": format!("{ED25519} alice@laptop")}))
        .await;
    let bare = alice.post(SIGNING, &json!({"key": ECDSA})).await;

    // Then the comment is the title of the first, and the second has an empty one
    assert_eq!(body(&commented, 201, "commented")["title"], "alice@laptop");
    assert_eq!(body(&bare, 201, "bare")["title"], "");
}

#[tokio::test]
async fn a_user_reaches_only_their_own_keys_by_id() {
    // Given a key of alice for access and one for signing
    let server = start().await;
    let alice = with(&server, ALICE_ADMIN);
    let bob = with(&server, BOB_ADMIN);
    let access = add(&alice, ACCESS, "laptop", ED25519).await["id"].clone();
    let signing = add(&alice, SIGNING, "laptop", ED25519).await["id"].clone();

    for path in [format!("{ACCESS}/{access}"), format!("{SIGNING}/{signing}")] {
        // When bob reads and deletes it by its ID
        let read = status(&bob, Method::GET, &path).await;
        let deleted = status(&bob, Method::DELETE, &path).await;

        // Then he finds nothing, and alice still holds it
        assert_eq!((read, deleted), (404, 404), "{path}");
        assert_eq!(status(&alice, Method::GET, &path).await, 200, "{path}");
    }
}

#[tokio::test]
async fn the_public_key_lists_answer_for_every_account_and_404_for_none() {
    // Given no keys
    let server = start().await;
    let anonymous = GoGithub::new(&server);

    for list in ["keys", "ssh_signing_keys"] {
        // When the lists of a user, an organization and the ghost user are read
        for login in [fixture::BOB, fixture::ORG, "ghost"] {
            let answer = anonymous.get(&format!("users/{login}/{list}")).await;

            // Then each is empty, as live `users/github/keys` and `users/ghost/keys` are
            // (2026-12-01)
            assert_eq!(body(&answer, 200, login), json!([]), "{login} {list}");
        }

        // When the list of an unknown login is read
        let unknown = anonymous.get(&format!("users/nobody-here/{list}")).await;

        // Then it is 404
        assert_eq!(unknown.status.as_u16(), 404, "{list}");
    }
}

#[tokio::test]
async fn a_classic_token_needs_the_scope_of_each_key_operation() {
    // Given alice's tokens with the read, the write and the admin key scopes, and her token
    // with `user` and `repo` only
    let server = start().await;
    let (read, write) = (with(&server, ALICE_READ), with(&server, ALICE_WRITE));
    let admin = with(&server, ALICE_ADMIN);
    let other = with(&server, fixture::ALICE_TOKEN);

    for (path, key, family) in [
        (ACCESS, ED25519, "public_key"),
        (SIGNING, ECDSA, "ssh_signing_key"),
    ] {
        let payload = json!({"title": "t", "key": key});
        let all = format!("admin:{family}, read:{family}, write:{family}");

        // When the token without a key scope reads and writes
        let hidden = other.get(path).await;
        let unwritten = other.post(path, &payload).await;

        // Then GitHub hides the route and names the scopes it accepts, as live
        // `gh api -i user/keys` and `user/ssh_signing_keys` answer a token without them
        // (2026-12-01)
        assert_eq!(hidden.status.as_u16(), 404, "{path}");
        assert_eq!(hidden.header("x-accepted-oauth-scopes"), all, "{path}");
        assert_eq!(unwritten.status.as_u16(), 404, "{path}");

        // When the read scope lists and adds
        let listed = read.get(path).await;
        let refused = read.post(path, &payload).await;

        // Then it reads and does not add
        assert_eq!(listed.status.as_u16(), 200, "{path}");
        assert_eq!(refused.status.as_u16(), 404, "{path}");
        assert_eq!(
            refused.header("x-accepted-oauth-scopes"),
            format!("admin:{family}, write:{family}"),
            "{path}"
        );

        // When the write scope adds, reads and deletes
        let id = body(&write.post(path, &payload).await, 201, "add")["id"].clone();
        let one = format!("{path}/{id}");
        let found = status(&write, Method::GET, &one).await;
        let kept = write.call(Method::DELETE, &one).await;

        // Then it adds and reads, and only the admin scope deletes
        assert_eq!(found, 200, "{path}");
        assert_eq!(kept.status.as_u16(), 404, "{path}");
        assert_eq!(
            kept.header("x-accepted-oauth-scopes"),
            format!("admin:{family}"),
            "{path}"
        );
        assert_eq!(status(&admin, Method::DELETE, &one).await, 204, "{path}");
    }
}

#[tokio::test]
async fn an_app_user_token_needs_the_key_permission_of_each_operation() {
    // Given alice's user token of an App that holds no key permission
    let server = start().await;
    let denied = with(&server, APP_WITHOUT_KEY_PERMISSIONS);
    let operations = [
        (Method::GET, "user/keys", "keys=read"),
        (Method::POST, "user/keys", "keys=write"),
        (Method::GET, "user/keys/1", "keys=read"),
        (Method::DELETE, "user/keys/1", "keys=write"),
        (
            Method::GET,
            "user/ssh_signing_keys",
            "git_signing_ssh_public_keys=read",
        ),
        (
            Method::POST,
            "user/ssh_signing_keys",
            "git_signing_ssh_public_keys=write",
        ),
        (
            Method::GET,
            "user/ssh_signing_keys/1",
            "git_signing_ssh_public_keys=read",
        ),
        (
            Method::DELETE,
            "user/ssh_signing_keys/1",
            "git_signing_ssh_public_keys=write",
        ),
    ];

    for (method, path, permission) in &operations {
        // When the token calls the operation
        let answer = if *method == Method::POST {
            denied.call_json(method.clone(), path, &json!({})).await
        } else {
            denied.call(method.clone(), path).await
        };

        // Then GitHub answers 403 and names the permission it accepts
        assert_eq!(answer.status.as_u16(), 403, "{method} {path}");
        assert_eq!(
            answer.header("x-accepted-github-permissions"),
            *permission,
            "{method} {path}"
        );
    }

    // When a user token of an App with the key permissions adds and deletes keys
    let allowed = with(&server, APP_WITH_KEY_PERMISSIONS);
    for (path, key) in [(ACCESS, ED25519), (SIGNING, ECDSA)] {
        let id = add(&allowed, path, "by an App", key).await["id"].clone();
        let listed = body(&allowed.get(path).await, 200, "list");
        let deleted = status(&allowed, Method::DELETE, &format!("{path}/{id}")).await;

        // Then they pass, and the write permission covers the read
        assert_eq!(keys(&listed), [key], "{path}");
        assert_eq!(deleted, 204, "{path}");
    }
}

#[tokio::test]
async fn the_key_operations_ask_an_anonymous_caller_to_sign_in() {
    // Given no credentials
    let server = start().await;
    let anonymous = GoGithub::new(&server);

    for path in [ACCESS, SIGNING] {
        // When the caller lists, adds and deletes
        let list = status(&anonymous, Method::GET, path).await;
        let add = anonymous.post(path, &json!({"key": ED25519})).await;
        let delete = status(&anonymous, Method::DELETE, &format!("{path}/1")).await;

        // Then each answers 401
        assert_eq!((list, add.status.as_u16(), delete), (401, 401, 401));
    }
}

#[tokio::test]
async fn deleting_a_user_drops_their_keys_and_frees_them_for_another_user() {
    // Given carol holds a key for access and for signing
    let server = start().await;
    let carol = with(&server, CAROL_ADMIN);
    let alice = with(&server, ALICE_ADMIN);
    add(&carol, ACCESS, "desk", ED25519).await;
    add(&carol, SIGNING, "desk", ED25519).await;
    let taken = alice.post(ACCESS, &json!({"key": ED25519})).await;
    assert_eq!(taken.status.as_u16(), 422);

    // When carol is deleted
    let deleted = server.admin(Method::DELETE, "user/carol", None).await;
    assert_eq!(deleted.status.as_u16(), 204);

    // Then alice can add the key for both uses
    assert_eq!(add(&alice, ACCESS, "mine", ED25519).await["key"], ED25519);
    assert_eq!(add(&alice, SIGNING, "mine", ED25519).await["key"], ED25519);

    // And an account created with her login starts without keys
    let recreated = server
        .admin(Method::POST, "user", Some(&json!({"login": "carol"})))
        .await;
    assert_eq!(recreated.status.as_u16(), 201, "{:?}", recreated.body);
    for list in ["keys", "ssh_signing_keys"] {
        let public = alice.get(&format!("users/carol/{list}")).await;
        assert_eq!(body(&public, 200, list), json!([]));
    }
}

#[tokio::test]
async fn the_admin_api_adds_a_key_with_the_time_github_last_saw_it() {
    // Given bob with no keys
    let server = start().await;
    let bob = with(&server, BOB_ADMIN);

    // When the admin API adds an access key that was used, and a signing key
    let used = server
        .admin(
            Method::POST,
            "user_key",
            Some(
                &json!({"user": "bob", "title": "desk", "key": format!("{RSA} bob@desk"),
                         "last_used": "2026-11-26T17:56:24Z"}),
            ),
        )
        .await;
    let signing = server
        .admin(
            Method::POST,
            "user_ssh_signing_key",
            Some(&json!({"user": "bob", "key": format!("{RSA} bob@desk")})),
        )
        .await;
    assert_eq!(used.status.as_u16(), 201, "{:?}", used.body);
    assert_eq!(signing.status.as_u16(), 201, "{:?}", signing.body);

    // Then bob and everyone else read the time of last use
    let list = body(&bob.get(ACCESS).await, 200, "list");
    assert_eq!(list[0]["key"], RSA);
    assert_eq!(list[0]["title"], "desk");
    assert_eq!(list[0]["last_used"], "2026-11-26T17:56:24Z");
    let public = body(&bob.get("users/bob/keys").await, 200, "public");
    assert_eq!(public[0]["last_used"], "2026-11-26T17:56:24Z");
    let signing = body(&bob.get(SIGNING).await, 200, "signing");
    assert_eq!(signing[0]["title"], "bob@desk");

    // When the admin API sends the key again with another title
    let again = server
        .admin(
            Method::POST,
            "user_key",
            Some(&json!({"user": "bob", "title": "old desk", "key": RSA})),
        )
        .await;
    assert_eq!(again.status.as_u16(), 201, "{:?}", again.body);

    // Then the same key has the new title and keeps its ID and time of last use
    let renamed = body(&bob.get(ACCESS).await, 200, "list");
    assert_eq!(renamed[0]["id"], list[0]["id"]);
    assert_eq!(renamed[0]["title"], "old desk");
    assert_eq!(renamed[0]["last_used"], "2026-11-26T17:56:24Z");

    // When the admin API sends the key again with an empty title
    let cleared = server
        .admin(
            Method::POST,
            "user_key",
            Some(&json!({"user": "bob", "title": "", "key": RSA})),
        )
        .await;
    assert_eq!(cleared.status.as_u16(), 201, "{:?}", cleared.body);

    // Then the title is empty
    let untitled = body(&bob.get(ACCESS).await, 200, "list");
    assert_eq!(untitled[0]["title"], "");

    // When the admin API gives the key to another user, or sends no key
    let taken = server
        .admin(
            Method::POST,
            "user_key",
            Some(&json!({"user": "alice", "key": RSA})),
        )
        .await;
    let invalid = server
        .admin(
            Method::POST,
            "user_key",
            Some(&json!({"user": "bob", "key": "not a key"})),
        )
        .await;

    // Then both are refused
    assert_eq!(taken.status.as_u16(), 422);
    assert_eq!(invalid.status.as_u16(), 422);
}
