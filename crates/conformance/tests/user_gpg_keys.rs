use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::Method;
use hubdouble_model::{Timestamp, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

/// `gpg --list-keys --with-colons` lists this key as 89CE0ADABFBCCDD3 with usage `sc`, the user
/// IDs `Alice <alice@example.com>` and `Alice (work) <alice@work.example>`, the encryption subkey
/// 579B79C0963BA359 and no expiry.
const RSA: &str = include_str!("../../api-users/testdata/gpg/rsa-with-encryption-subkey.asc");
/// gpg lists this key as D975ACFA85F452CD, `Bob <bob@example.com>`, expiring at 1830297600
/// (2028-01-01T00:00:00Z), with the encryption subkey 02C97689D7B7445E.
const EXPIRING: &str = include_str!("../../api-users/testdata/gpg/ed25519-expiring.asc");
/// gpg lists this key as A1AE74AD153D6256 with usage `c`, the user ID
/// `Carol <1003+carol@users.noreply.github.com>` and the signing subkey F757692A8DBABE93.
const CERTIFY_ONLY: &str =
    include_str!("../../api-users/testdata/gpg/certify-only-with-signing-subkey.asc");
const TWO_KEYS: &str = include_str!("../../api-users/testdata/gpg/two-keys.asc");
/// gpg lists this key as E221AC436BDA583C with the revoked encryption subkey 1EA463CD6EA37C86
/// and the signing subkey DC12173E403E0973.
const REVOKED_SUBKEY: &str =
    include_str!("../../api-users/testdata/gpg/revoked-encryption-subkey.asc");

/// gpg lists these two keys as 01155828DBFEA3CB and EFEFFF3A954EA32B, each with the subkey
/// FD9F66DB8DE98DAE.
const SHARED_SUBKEY_FIRST: &str =
    include_str!("../../api-users/testdata/gpg/shared-subkey-first.asc");
/// gpg lists this key as FAF48895AA5A5E45 with the user IDs `Hana <hana@example.com>` and
/// `Hana (work) <hana@example.com>`.
const SAME_ADDRESS: &str =
    include_str!("../../api-users/testdata/gpg/two-user-ids-one-address.asc");
const SHARED_SUBKEY_SECOND: &str =
    include_str!("../../api-users/testdata/gpg/shared-subkey-second.asc");

const ALICE_ADMIN: &str = "ghp_alice_with_the_gpg_admin_scope";
const ALICE_WRITE: &str = "ghp_alice_with_the_gpg_write_scope";
const ALICE_READ: &str = "ghp_alice_with_the_gpg_read_scope";
const BOB_ADMIN: &str = "ghp_bob_with_the_gpg_admin_scope";
const CAROL_ADMIN: &str = "ghp_carol_with_the_gpg_admin_scope";
const APP_WITHOUT_KEY_PERMISSIONS: &str = "ghu_alice_without_gpg_permissions";
const APP_WITH_KEY_PERMISSIONS: &str = "ghu_alice_with_gpg_permissions";
const KEY_APP_ID: i64 = 4040;

const KEYS: &str = "user/gpg_keys";

async fn start() -> TestServer {
    let token = |user: &str, token: &str, level: &str| {
        json!({"kind": "token", "user": user, "token": token,
               "scopes": [format!("{level}:gpg_key")]})
    };
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(json!({"kind": "app", "id": KEY_APP_ID, "slug": "gpg-app",
                   "owner": fixture::ORG, "public_key": fixture::APP_PUBLIC_KEY,
                   "permissions": {"gpg_keys": "write"}, "events": []}))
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

async fn add(client: &GoGithub, armored: &str) -> Value {
    let answer = client
        .post(KEYS, &json!({"armored_public_key": armored}))
        .await;
    body(&answer, 201, "add")
}

fn key_ids(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap_or_else(|| panic!("not a list: {list}"))
        .iter()
        .map(|k| k["key_id"].as_str().unwrap_or_default())
        .collect()
}

fn capabilities(key: &Value) -> [&Value; 4] {
    [
        &key["can_sign"],
        &key["can_certify"],
        &key["can_encrypt_comms"],
        &key["can_encrypt_storage"],
    ]
}

fn first_packet_byte(key: &Value) -> u8 {
    let text = key["public_key"].as_str().unwrap_or_default();
    STANDARD
        .decode(text)
        .unwrap_or_else(|e| panic!("{text}: {e}"))[0]
}

fn email<'k>(key: &'k Value, address: &str) -> &'k Value {
    key["emails"]
        .as_array()
        .and_then(|list| list.iter().find(|e| e["email"] == address))
        .unwrap_or_else(|| panic!("no {address} in {key}"))
}

#[tokio::test]
async fn a_user_adds_reads_and_deletes_a_gpg_key() {
    // Given alice, whose verified address is alice@example.com
    let server = start().await;
    let alice = with(&server, ALICE_ADMIN);
    assert_eq!(body(&alice.get(KEYS).await, 200, "list"), json!([]));

    // When she adds her key with a name
    let created = alice
        .post(
            KEYS,
            &json!({"name": "work laptop", "armored_public_key": RSA}),
        )
        .await;

    // Then the answer holds what the key says: its ID, its capabilities, no expiry and its
    // addresses, of which only the one that GitHub verified for her is verified
    let key = body(&created, 201, "create");
    let id = key["id"].as_i64().unwrap_or_else(|| panic!("{key}"));
    assert_eq!(key["name"], "work laptop");
    assert_eq!(key["key_id"], "89CE0ADABFBCCDD3");
    assert_eq!(key["primary_key_id"], Value::Null);
    assert_eq!(key["raw_key"], RSA);
    assert_eq!(capabilities(&key), [true, true, false, false]);
    assert_eq!(key["expires_at"], Value::Null);
    assert_eq!(key["revoked"], false);
    assert_eq!(email(&key, "alice@example.com")["verified"], true);
    assert_eq!(email(&key, "alice@work.example")["verified"], false);
    assert_eq!(key["emails"].as_array().map(Vec::len), Some(2));

    // And `public_key` is the primary key packet alone in the new packet format, and the time
    // has milliseconds, as live `users/web-flow/gpg_keys` writes both (2026-12-01)
    assert_eq!(first_packet_byte(&key), 0xC6);
    let created_at = key["created_at"].as_str().unwrap_or_default();
    assert_eq!(created_at.rsplit_once('.').map(|(_, ms)| ms), Some("000Z"));

    // And its subkey has its own ID, names the key as its primary key, and encrypts
    let subkeys = key["subkeys"].as_array().unwrap_or_else(|| panic!("{key}"));
    assert_eq!(subkeys.len(), 1);
    let subkey = &subkeys[0];
    assert_eq!(subkey["key_id"], "579B79C0963BA359");
    assert_eq!(subkey["primary_key_id"], id);
    assert_ne!(subkey["id"], id);
    assert_eq!(capabilities(subkey), [false, false, true, true]);
    assert_eq!(first_packet_byte(subkey), 0xCE);
    assert_eq!(subkey["raw_key"], Value::Null);
    assert_eq!(subkey["emails"], json!([]));
    assert_eq!(subkey["subkeys"], json!([]));
    assert_eq!(subkey["created_at"], key["created_at"]);

    // And she reads it alone and in her list
    let path = format!("{KEYS}/{id}");
    assert_eq!(body(&alice.get(&path).await, 200, "get"), key);
    assert_eq!(body(&alice.get(KEYS).await, 200, "list"), json!([key]));

    // And anyone reads it with its name in her public list, as live `users/{username}/gpg_keys`
    // shows the name of a key that has one (2026-12-01)
    let public = body(
        &GoGithub::new(&server).get("users/alice/gpg_keys").await,
        200,
        "public",
    );
    assert_eq!(public, json!([key]));

    // And the subkey is no key of its own
    let by_subkey = format!("{KEYS}/{}", subkey["id"]);
    assert_eq!(status(&alice, Method::GET, &by_subkey).await, 404);
    assert_eq!(status(&alice, Method::DELETE, &by_subkey).await, 404);

    // When she deletes the key
    assert_eq!(status(&alice, Method::DELETE, &path).await, 204);

    // Then it is gone from every read, and a second delete finds nothing
    assert_eq!(status(&alice, Method::GET, &path).await, 404);
    assert_eq!(status(&alice, Method::DELETE, &path).await, 404);
    assert_eq!(body(&alice.get(KEYS).await, 200, "list"), json!([]));
    assert_eq!(
        body(&alice.get("users/alice/gpg_keys").await, 200, "public"),
        json!([])
    );
}

#[tokio::test]
async fn an_address_of_a_key_is_verified_once_github_verified_it_for_the_user() {
    // Given alice's key, which names an address that she does not hold
    let server = start().await;
    let alice = with(&server, ALICE_ADMIN);
    let id = add(&alice, RSA).await["id"].clone();
    let path = format!("{KEYS}/{id}");

    // When she adds the address, which GitHub has not verified yet
    alice
        .post("user/emails", &json!({"emails": ["alice@work.example"]}))
        .await;

    // Then the key still shows it unverified
    let unverified = body(&alice.get(&path).await, 200, "get");
    assert_eq!(email(&unverified, "alice@work.example")["verified"], false);

    // When GitHub verifies it
    server
        .admin(
            Method::POST,
            "user_email",
            Some(&json!({"user": "alice", "email": "alice@work.example"})),
        )
        .await;

    // Then the key shows it verified, in her read and in the public list
    let verified = body(&alice.get(&path).await, 200, "get");
    assert_eq!(email(&verified, "alice@work.example")["verified"], true);
    let public = body(&alice.get("users/alice/gpg_keys").await, 200, "public");
    assert_eq!(email(&public[0], "alice@work.example")["verified"], true);
}

#[tokio::test]
async fn a_key_shows_its_expiry_and_which_of_its_keys_signs() {
    // Given bob and carol
    let server = start().await;
    let bob = with(&server, BOB_ADMIN);
    let carol = with(&server, CAROL_ADMIN);

    // When bob adds a key that expires, with an address that he does not hold
    let expiring = add(&bob, EXPIRING).await;

    // Then the key and its subkey expire when gpg says, the address is not verified, and a
    // key without a name has a null one
    assert_eq!(expiring["key_id"], "D975ACFA85F452CD");
    assert_eq!(expiring["expires_at"], "2028-01-01T00:00:00.000Z");
    assert_eq!(
        expiring["subkeys"][0]["expires_at"],
        "2028-01-01T00:00:00.000Z"
    );
    assert_eq!(email(&expiring, "bob@example.com")["verified"], false);
    assert_eq!(expiring["name"], Value::Null);

    // And his public list leaves the name out, as live `users/web-flow/gpg_keys` has no `name`
    // for a key without one (2026-12-01)
    let public = body(&bob.get("users/bob/gpg_keys").await, 200, "public");
    assert_eq!(public[0]["key_id"], "D975ACFA85F452CD");
    assert!(public[0].get("name").is_none(), "{public}");

    // When carol adds a key whose primary key only certifies, with her noreply address
    let split = add(&carol, CERTIFY_ONLY).await;

    // Then the primary key does not sign and the subkey does, and the address is hers
    assert_eq!(split["key_id"], "A1AE74AD153D6256");
    assert_eq!(capabilities(&split), [false, true, false, false]);
    assert_eq!(split["subkeys"][0]["key_id"], "F757692A8DBABE93");
    assert_eq!(
        capabilities(&split["subkeys"][0]),
        [true, false, false, false]
    );
    assert_eq!(
        email(&split, "1003+carol@users.noreply.github.com")["verified"],
        true
    );

    // When bob adds a key that revoked one of its two subkeys
    let partly = add(&bob, REVOKED_SUBKEY).await;

    // Then only that subkey is revoked, as live `users/jwiegley/gpg_keys` shows revoked
    // subkeys of a key that is not revoked (2026-12-01)
    assert_eq!(partly["revoked"], false);
    assert_eq!(partly["subkeys"][0]["key_id"], "1EA463CD6EA37C86");
    assert_eq!(partly["subkeys"][0]["revoked"], true);
    assert_eq!(partly["subkeys"][1]["key_id"], "DC12173E403E0973");
    assert_eq!(partly["subkeys"][1]["revoked"], false);
}

#[tokio::test]
async fn a_text_that_is_not_one_armored_public_key_is_refused_with_422() {
    // Given alice
    let server = start().await;
    let alice = with(&server, ALICE_ADMIN);
    let cut = &RSA[..RSA.len() / 2];
    let unarmored = "xsBNBGlVugABCADH";

    let two_blocks = format!("{RSA}{EXPIRING}");

    for text in ["not a key", cut, unarmored, TWO_KEYS, &two_blocks, ""] {
        // When she sends a text that is not one key, or two keys in one or two blocks, which GitHub
        // refuses (cli/cli issue 6839)
        let answer = alice.post(KEYS, &json!({"armored_public_key": text})).await;

        // Then GitHub refuses it with the error that the GitHub CLI reads (cli/cli pull
        // request 6528)
        assert_eq!(answer.status.as_u16(), 422, "{text}");
        let error = &answer.json()["errors"][0];
        assert_eq!(error["resource"], "GpgKey", "{text}");
        assert_eq!(error["code"], "custom", "{text}");
    }

    // When she sends no key, a key that is no string, or no object
    let missing = alice.post(KEYS, &json!({"name": "n"})).await;
    let number = alice.post(KEYS, &json!({"armored_public_key": 7})).await;
    let list = alice.post(KEYS, &json!([RSA])).await;

    // Then each is refused, and she holds no key
    assert_eq!(missing.status.as_u16(), 422);
    assert_eq!(number.status.as_u16(), 422);
    assert_eq!(list.status.as_u16(), 422);
    assert_eq!(body(&alice.get(KEYS).await, 200, "list"), json!([]));
}

#[tokio::test]
async fn a_key_that_an_account_already_holds_is_refused_with_422() {
    // Given alice holds a key
    let server = start().await;
    let alice = with(&server, ALICE_ADMIN);
    let bob = with(&server, BOB_ADMIN);
    let id = add(&alice, RSA).await["id"].clone();

    // When she adds it again, and bob adds it
    let again = alice.post(KEYS, &json!({"armored_public_key": RSA})).await;
    let taken = bob.post(KEYS, &json!({"armored_public_key": RSA})).await;

    // Then both are refused with the `key_id` and `public_key` errors that the GitHub CLI
    // matches (`pkg/cmd/gpg-key/add/http.go` and its test at cli/cli b4771463)
    for answer in [&again, &taken] {
        assert_eq!(answer.status.as_u16(), 422);
        let errors = answer.json()["errors"].clone();
        assert_eq!(errors[0]["resource"], "GpgKey");
        assert_eq!(errors[0]["field"], "key_id");
        assert_eq!(errors[0]["code"], "custom");
        assert_eq!(errors[0]["message"], "key_id already exists");
        assert_eq!(errors[1]["field"], "public_key");
        assert_eq!(errors[1]["message"], "public_key already exists");
    }
    assert_eq!(body(&bob.get(KEYS).await, 200, "list"), json!([]));

    // When alice deletes it
    let deleted = status(&alice, Method::DELETE, &format!("{KEYS}/{id}")).await;
    assert_eq!(deleted, 204);

    // Then bob can add it
    assert_eq!(add(&bob, RSA).await["key_id"], "89CE0ADABFBCCDD3");
}

#[tokio::test]
async fn a_user_reaches_only_their_own_gpg_keys_by_id() {
    // Given keys of alice and bob
    let server = start().await;
    let alice = with(&server, ALICE_ADMIN);
    let bob = with(&server, BOB_ADMIN);
    let hers = format!("{KEYS}/{}", add(&alice, RSA).await["id"]);
    add(&bob, EXPIRING).await;

    // When bob reads and deletes alice's key by its ID
    let read = status(&bob, Method::GET, &hers).await;
    let deleted = status(&bob, Method::DELETE, &hers).await;

    // Then he finds nothing, each list holds its owner's key, and alice still holds hers
    assert_eq!((read, deleted), (404, 404));
    assert_eq!(status(&alice, Method::GET, &hers).await, 200);
    assert_eq!(
        key_ids(&body(&bob.get(KEYS).await, 200, "list")),
        ["D975ACFA85F452CD"]
    );
    let public = body(&bob.get("users/alice/gpg_keys").await, 200, "public");
    assert_eq!(key_ids(&public), ["89CE0ADABFBCCDD3"]);
}

#[tokio::test]
async fn the_public_gpg_key_list_answers_for_every_account_and_404_for_none() {
    // Given alice holds two keys
    let server = start().await;
    let alice = with(&server, ALICE_ADMIN);
    add(&alice, RSA).await;
    add(&alice, CERTIFY_ONLY).await;
    let anonymous = GoGithub::new(&server);

    // When her list is read in pages of one
    let first = anonymous.get("users/alice/gpg_keys?per_page=1").await;
    let second = anonymous
        .get("users/alice/gpg_keys?per_page=1&page=2")
        .await;

    // Then the keys come in the order she added them
    assert_eq!(key_ids(&body(&first, 200, "first")), ["89CE0ADABFBCCDD3"]);
    assert!(first.header("link").contains("rel=\"next\""));
    assert_eq!(key_ids(&body(&second, 200, "second")), ["A1AE74AD153D6256"]);

    // When the lists of a user without keys, an organization and the ghost user are read
    for login in [fixture::BOB, fixture::ORG, "ghost"] {
        let answer = anonymous.get(&format!("users/{login}/gpg_keys")).await;

        // Then each is empty, as live `users/github/gpg_keys` is (2026-12-01)
        assert_eq!(body(&answer, 200, login), json!([]), "{login}");
    }

    // When the list of an unknown login is read
    let unknown = anonymous.get("users/nobody-here/gpg_keys").await;

    // Then it is 404
    assert_eq!(unknown.status.as_u16(), 404);
}

#[tokio::test]
async fn a_classic_token_needs_the_scope_of_each_gpg_key_operation() {
    // Given alice's tokens with the read, the write and the admin scope, and her token with
    // `user` and `repo` only
    let server = start().await;
    let (read, write) = (with(&server, ALICE_READ), with(&server, ALICE_WRITE));
    let admin = with(&server, ALICE_ADMIN);
    let other = with(&server, fixture::ALICE_TOKEN);
    let payload = json!({"armored_public_key": RSA});

    // When the token without a key scope reads and writes
    let hidden = other.get(KEYS).await;
    let unwritten = other.post(KEYS, &payload).await;

    // Then GitHub hides the route and names the scopes it accepts, as live
    // `gh api -i user/gpg_keys` answers a token without them (2026-12-01), and as the GitHub
    // CLI reads a 404 from the POST (`pkg/cmd/gpg-key/add/http.go` at cli/cli b4771463)
    assert_eq!(hidden.status.as_u16(), 404);
    assert_eq!(
        hidden.header("x-accepted-oauth-scopes"),
        "admin:gpg_key, read:gpg_key, write:gpg_key"
    );
    assert_eq!(unwritten.status.as_u16(), 404);

    // When the read scope lists and adds
    let listed = read.get(KEYS).await;
    let refused = read.post(KEYS, &payload).await;

    // Then it reads and does not add
    assert_eq!(listed.status.as_u16(), 200);
    assert_eq!(refused.status.as_u16(), 404);
    assert_eq!(
        refused.header("x-accepted-oauth-scopes"),
        "admin:gpg_key, write:gpg_key"
    );

    // When the write scope adds, reads and deletes
    let id = body(&write.post(KEYS, &payload).await, 201, "add")["id"].clone();
    let one = format!("{KEYS}/{id}");
    let found = status(&write, Method::GET, &one).await;
    let kept = write.call(Method::DELETE, &one).await;

    // Then it adds and reads, and only the admin scope deletes
    assert_eq!(found, 200);
    assert_eq!(kept.status.as_u16(), 404);
    assert_eq!(kept.header("x-accepted-oauth-scopes"), "admin:gpg_key");
    assert_eq!(status(&admin, Method::DELETE, &one).await, 204);
}

#[tokio::test]
async fn an_app_user_token_needs_the_gpg_key_permission_of_each_operation() {
    // Given alice's user token of an App that holds no key permission
    let server = start().await;
    let denied = with(&server, APP_WITHOUT_KEY_PERMISSIONS);
    let operations = [
        (Method::GET, "user/gpg_keys", "gpg_keys=read"),
        (Method::POST, "user/gpg_keys", "gpg_keys=write"),
        (Method::GET, "user/gpg_keys/1", "gpg_keys=read"),
        (Method::DELETE, "user/gpg_keys/1", "gpg_keys=write"),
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

    // When a user token of an App with the permission adds, lists and deletes a key
    let allowed = with(&server, APP_WITH_KEY_PERMISSIONS);
    let id = add(&allowed, RSA).await["id"].clone();
    let listed = body(&allowed.get(KEYS).await, 200, "list");
    let deleted = status(&allowed, Method::DELETE, &format!("{KEYS}/{id}")).await;

    // Then they pass, and the write permission covers the read
    assert_eq!(key_ids(&listed), ["89CE0ADABFBCCDD3"]);
    assert_eq!(deleted, 204);
}

#[tokio::test]
async fn the_gpg_key_operations_ask_an_anonymous_caller_to_sign_in() {
    // Given no credentials
    let server = start().await;
    let anonymous = GoGithub::new(&server);

    // When the caller lists, adds and deletes
    let list = status(&anonymous, Method::GET, KEYS).await;
    let add = anonymous
        .post(KEYS, &json!({"armored_public_key": RSA}))
        .await;
    let delete = status(&anonymous, Method::DELETE, "user/gpg_keys/1").await;

    // Then each answers 401
    assert_eq!((list, add.status.as_u16(), delete), (401, 401, 401));
}

#[tokio::test]
async fn deleting_a_user_drops_their_gpg_keys_and_frees_them_for_another_user() {
    // Given carol holds a key
    let server = start().await;
    let carol = with(&server, CAROL_ADMIN);
    let alice = with(&server, ALICE_ADMIN);
    add(&carol, CERTIFY_ONLY).await;
    let taken = alice
        .post(KEYS, &json!({"armored_public_key": CERTIFY_ONLY}))
        .await;
    assert_eq!(taken.status.as_u16(), 422);

    // When carol is deleted
    let deleted = server.admin(Method::DELETE, "user/carol", None).await;
    assert_eq!(deleted.status.as_u16(), 204);

    // Then alice can add the key, and its noreply address is not hers
    let hers = add(&alice, CERTIFY_ONLY).await;
    assert_eq!(hers["key_id"], "A1AE74AD153D6256");
    assert_eq!(
        email(&hers, "1003+carol@users.noreply.github.com")["verified"],
        false
    );

    // And an account created with carol's login starts without keys
    let recreated = server
        .admin(Method::POST, "user", Some(&json!({"login": "carol"})))
        .await;
    assert_eq!(recreated.status.as_u16(), 201, "{:?}", recreated.body);
    let public = alice.get("users/carol/gpg_keys").await;
    assert_eq!(body(&public, 200, "public"), json!([]));
}

#[tokio::test]
async fn the_admin_api_adds_a_gpg_key_for_a_user() {
    // Given bob with no keys
    let server = start().await;
    let bob = with(&server, BOB_ADMIN);
    let send = |user: &'static str, name: Option<&'static str>, armored: &'static str| {
        let mut entry = json!({"user": user, "armored_public_key": armored});
        if let Some(name) = name {
            entry["name"] = json!(name);
        }
        let server = &server;
        async move {
            server
                .admin(Method::POST, "user_gpg_key", Some(&entry))
                .await
                .status
                .as_u16()
        }
    };

    // When the admin API adds his key
    assert_eq!(send("bob", Some("desk"), EXPIRING).await, 201);

    // Then he reads it
    let list = body(&bob.get(KEYS).await, 200, "list");
    assert_eq!(key_ids(&list), ["D975ACFA85F452CD"]);
    assert_eq!(list[0]["name"], "desk");

    // When the admin API sends the key again with another name
    assert_eq!(send("bob", Some("old desk"), EXPIRING).await, 201);

    // Then the same key has the new name
    let renamed = body(&bob.get(KEYS).await, 200, "list");
    assert_eq!(renamed[0]["id"], list[0]["id"]);
    assert_eq!(renamed[0]["name"], "old desk");

    // When the admin API gives the key to another user, or sends a text that is no key
    // Then both are refused
    assert_eq!(send("alice", None, EXPIRING).await, 422);
    assert_eq!(send("bob", None, "not a key").await, 422);
}

#[tokio::test]
async fn the_web_flow_user_lists_the_key_that_signs_the_commits_of_the_server() {
    // Given a server without an account named web-flow
    let server = start().await;
    let anonymous = GoGithub::new(&server);

    // When the GPG keys of web-flow are listed, as a client does to check a commit that
    // GitHub signed (live `users/web-flow/gpg_keys` lists GitHub's keys, 2026-12-01)
    let listed = body(
        &anonymous.get("users/web-flow/gpg_keys").await,
        200,
        "web-flow",
    );

    // Then the list holds the one signing key of the server, with GitHub's verified address
    let keys = listed.as_array().unwrap_or_else(|| panic!("{listed}"));
    assert_eq!(keys.len(), 1, "{listed}");
    let key = &keys[0];
    assert_eq!(key["can_sign"], true);
    assert_eq!(
        key["emails"],
        json!([{"email": "noreply@github.com", "verified": true}])
    );
    assert_eq!(key["subkeys"], json!([]));
    assert_eq!(first_packet_byte(key), 0xC6);
    let raw = key["raw_key"].as_str().unwrap_or_default();
    assert!(
        raw.starts_with("-----BEGIN PGP PUBLIC KEY BLOCK-----"),
        "{raw}"
    );
    assert_eq!(key["key_id"].as_str().map(str::len), Some(16));

    // And web-flow has no SSH keys, as live `users/web-flow/keys` and `ssh_signing_keys` are
    // empty (2026-12-01)
    for list in ["keys", "ssh_signing_keys"] {
        let answer = anonymous.get(&format!("users/web-flow/{list}")).await;
        assert_eq!(body(&answer, 200, list), json!([]), "{list}");
    }

    // When alice uploads that key as her own
    let taken = with(&server, ALICE_ADMIN)
        .post(KEYS, &json!({"armored_public_key": raw}))
        .await;

    // Then it is a key that the server already holds
    assert_eq!(taken.status.as_u16(), 422);
    assert_eq!(taken.json()["errors"][0]["field"], "key_id");

    // When an account takes the login
    let created = server
        .admin(Method::POST, "user", Some(&json!({"login": "web-flow"})))
        .await;
    assert_eq!(created.status.as_u16(), 201, "{:?}", created.body);

    // Then the list is that account's, which holds no key
    let seeded = anonymous.get("users/web-flow/gpg_keys").await;
    assert_eq!(body(&seeded, 200, "seeded"), json!([]));
}

#[tokio::test]
async fn a_key_with_a_subkey_that_another_key_holds_is_refused_with_422() {
    // Given alice holds a key with a subkey
    let server = start().await;
    let alice = with(&server, ALICE_ADMIN);
    let bob = with(&server, BOB_ADMIN);
    let first = add(&alice, SHARED_SUBKEY_FIRST).await;
    assert_eq!(first["subkeys"][0]["key_id"], "FD9F66DB8DE98DAE");

    for client in [&alice, &bob] {
        // When a second key with another primary key and the same subkey is added
        let answer = client
            .post(KEYS, &json!({"armored_public_key": SHARED_SUBKEY_SECOND}))
            .await;

        // Then GitHub names the subkey in one error without a key ID field, the answer that
        // integrations/terraform-provider-github issue 2743 records and clients match
        assert_eq!(answer.status.as_u16(), 422);
        let errors = answer.json()["errors"].clone();
        assert_eq!(errors.as_array().map(Vec::len), Some(1), "{errors}");
        assert_eq!(errors[0]["resource"], "GpgKey");
        assert_eq!(errors[0]["code"], "custom");
        assert_eq!(
            errors[0]["message"],
            "The key was not added because one or more subkeys already exist: FD9F66DB8DE98DAE"
        );
    }

    // And only the first key is stored
    assert_eq!(
        key_ids(&body(&alice.get(KEYS).await, 200, "list")),
        ["01155828DBFEA3CB"]
    );
    assert_eq!(body(&bob.get(KEYS).await, 200, "list"), json!([]));

    // When the admin API sends the second key for alice
    let seeded = server
        .admin(
            Method::POST,
            "user_gpg_key",
            Some(&json!({"user": "alice", "armored_public_key": SHARED_SUBKEY_SECOND})),
        )
        .await;

    // Then it is refused too
    assert_eq!(seeded.status.as_u16(), 422);
}

#[tokio::test]
async fn an_address_of_two_user_ids_is_listed_twice_until_it_is_verified() {
    // Given bob adds a key whose two user IDs name one address that he does not hold
    let server = start().await;
    let bob = with(&server, BOB_ADMIN);
    let key = add(&bob, SAME_ADDRESS).await;
    let path = format!("{KEYS}/{}", key["id"]);

    // Then the address is listed for each user ID, as live `users/jsha/gpg_keys` lists an
    // address that is not verified (2026-12-02)
    assert_eq!(
        key["emails"],
        json!([{"email": "hana@example.com", "verified": false},
               {"email": "hana@example.com", "verified": false}])
    );

    // When GitHub verifies the address for bob
    let verified = server
        .admin(
            Method::POST,
            "user_email",
            Some(&json!({"user": "bob", "email": "hana@example.com"})),
        )
        .await;
    assert_eq!(verified.status.as_u16(), 201, "{:?}", verified.body);

    // Then it is listed once, as live `users/drwetter/gpg_keys` lists a verified address of
    // two user IDs (2026-12-02)
    let read = body(&bob.get(&path).await, 200, "get");
    assert_eq!(
        read["emails"],
        json!([{"email": "hana@example.com", "verified": true}])
    );
}
