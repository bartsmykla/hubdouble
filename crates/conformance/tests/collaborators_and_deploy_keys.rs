use std::collections::BTreeMap;

use http::Method;
use hubdouble_model::{Access, Timestamp, Token, TokenKind};
use hubdouble_store::{Repos, Tokens};
use hubdouble_testkit::{Answer, Delivery, GoGithub, TestServer, fixture, validate};
use serde_json::{Value, json};

const INSTALLATION_TOKEN: &str = "ghs_collaborators_conformance_installation";
const APP_USER_TOKEN: &str = "ghu_carol_of_an_app_without_administration";
const DAVE: &str = "dave";
const DAVE_TOKEN: &str = "ghp_da5e00000000000000000000000000000000";
const NOTES: &str = "repos/alice/notes";
const PUBLIC: &str = "repos/acme/public";
const KEY_ONE: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHaSw601QLuAPAILOu5mzYiHEjI06gxucUPArdc/9DHt";
const KEY_TWO: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAID/EzP50WHDiwNmfcfMP8GVsje3UHMHX09N2sNvmheLz";
const KEY_THREE: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIItbnbDBPbJCVsgpqjZKqQxtLroxi5IypKuTE7lU01Vf";

fn entries() -> Vec<Value> {
    let mut entries = fixture::seed();
    for entry in &mut entries {
        if entry["kind"] == "app" {
            entry["events"] = json!(["member", "deploy_key"]);
            entry["permissions"]["members"] = json!("read");
            entry["permissions"]["deployments"] = json!("read");
        }
        if entry["kind"] == "installation" {
            entry["permissions"]["members"] = json!("read");
            entry["permissions"]["deployments"] = json!("read");
        }
    }
    entries.push(json!({"kind": "user", "id": 1004, "login": DAVE,
                        "tokens": [{"token": DAVE_TOKEN}]}));
    entries.push(
        json!({"kind": "repository", "owner": fixture::ALICE, "name": "notes",
                        "visibility": "private", "files": {"README.md": "# notes\n"}}),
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
                token: INSTALLATION_TOKEN.to_owned(),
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
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: APP_USER_TOKEN.to_owned(),
                kind: TokenKind::User,
                app_id: Some(fixture::APP_ID),
                installation_id: None,
                user_id: Some(fixture::CAROL_ID),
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

fn user(server: &TestServer, token: &str) -> GoGithub {
    GoGithub::new(server).with_token(token)
}

fn checked(answer: &Answer, status: u16) -> Value {
    assert_eq!(
        answer.status.as_u16(),
        status,
        "{}",
        String::from_utf8_lossy(&answer.body)
    );
    if answer.body.is_empty() {
        Value::Null
    } else {
        answer.json()
    }
}

async fn put(client: &GoGithub, path: &str, body: &Value) -> Answer {
    client.call_json(Method::PUT, path, body).await
}

async fn role(server: &TestServer, login: &str) -> Value {
    let alice = user(server, fixture::ALICE_TOKEN);
    let path = format!("{PUBLIC}/collaborators/{login}/permission");
    checked(&alice.get(&path).await, 200)["role_name"].clone()
}

async fn deliveries(server: &TestServer, event: &str) -> Vec<Value> {
    let all: Vec<Delivery> = server.deliveries_in_queue_order().await;
    all.iter()
        .filter(|d| d.header("x-github-event") == event)
        .map(|d| {
            assert!(d.signed_with(fixture::WEBHOOK_SECRET), "unsigned {event}");
            let payload = d.json();
            let action = payload["action"].as_str().map(str::to_owned);
            validate::webhook_payload(event, action.as_deref(), &payload)
                .unwrap_or_else(|e| panic!("{event}: {e:?}"));
            payload
        })
        .collect()
}

fn ids(list: &Value) -> Vec<i64> {
    list.as_array()
        .unwrap_or_else(|| panic!("not a list: {list}"))
        .iter()
        .map(|i| i["id"].as_i64().unwrap_or_default())
        .collect()
}

#[tokio::test]
async fn an_outside_user_is_invited_and_becomes_a_collaborator_only_on_accepting() {
    // Given alice, an owner of acme, and carol, who is not a member of acme
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let carol = user(&server, fixture::CAROL_TOKEN);

    // When alice adds carol to acme/public as a triager
    let invited = put(
        &alice,
        &format!("{PUBLIC}/collaborators/carol"),
        &json!({"permission": "triage"}),
    )
    .await;
    let invitation = checked(&invited, 201);
    let before = role(&server, fixture::CAROL).await;
    let sent_before = deliveries(&server, "member").await;
    let pending = checked(&carol.get("user/repository_invitations").await, 200);
    let accepted = carol
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", invitation["id"]),
        )
        .await;
    let after = role(&server, fixture::CAROL).await;
    let left = checked(&carol.get("user/repository_invitations").await, 200);
    let sent = deliveries(&server, "member").await;

    // Then GitHub's invitation names both users, the triage role, and the invitee's URL
    let id = invitation["id"].as_i64().unwrap_or_default();
    assert_eq!(invitation["invitee"]["login"], "carol");
    assert_eq!(invitation["inviter"]["login"], "alice");
    assert_eq!(invitation["permissions"], "triage");
    assert!(
        invitation["node_id"]
            .as_str()
            .is_some_and(|n| n.starts_with("RI_")),
        "{invitation}"
    );
    assert_eq!(invitation["expired"], false);
    assert_eq!(invitation["repository"]["full_name"], "acme/public");
    assert!(
        invitation["repository"].get("git_url").is_none(),
        "{invitation}"
    );
    assert!(
        invitation["url"]
            .as_str()
            .is_some_and(|u| u.ends_with(&format!("/user/repository_invitations/{id}"))),
        "{invitation}"
    );
    assert!(
        invitation["html_url"]
            .as_str()
            .is_some_and(|u| u.ends_with("/acme/public/invitations")),
        "{invitation}"
    );

    // And carol had no role until she accepted, and has the triage role after
    assert_eq!(before, "");
    assert_eq!(sent_before.len(), 0, "{sent_before:?}");
    assert_eq!(ids(&pending), vec![id]);
    checked(&accepted, 204);
    assert_eq!(after, "triage");
    assert_eq!(ids(&left), Vec::<i64>::new());

    // And only the acceptance sent member added, for carol, without the changes that the
    // webhook schema allows only for a write or admin role
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["action"], "added");
    assert_eq!(sent[0]["member"]["login"], "carol");
    assert_eq!(sent[0]["sender"]["login"], "carol");
    assert!(sent[0].get("changes").is_none(), "{}", sent[0]);
    assert_eq!(sent[0]["repository"]["full_name"], "acme/public");
}

#[tokio::test]
async fn an_organization_member_is_added_at_once_and_a_collaborator_changes_role_or_leaves() {
    // Given alice, an owner of acme, and bob, a member of acme without a role on acme/public
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let path = format!("{PUBLIC}/collaborators/bob");

    // When alice adds bob as a maintainer, adds him again as an admin, and removes him
    let added = put(&alice, &path, &json!({"permission": "maintain"})).await;
    let listed = checked(&alice.get(&format!("{PUBLIC}/invitations")).await, 200);
    let maintains = role(&server, fixture::BOB).await;
    let quiet = deliveries(&server, "member").await;
    let promoted = put(&alice, &path, &json!({"permission": "admin"})).await;
    let administers = role(&server, fixture::BOB).await;
    let same = put(&alice, &path, &json!({})).await;
    let removed = alice.call(Method::DELETE, &path).await;
    let gone = role(&server, fixture::BOB).await;
    let sent = deliveries(&server, "member").await;

    // Then the member was added without an invitation or a member event
    checked(&added, 204);
    assert_eq!(ids(&listed), Vec::<i64>::new());
    assert_eq!(maintains, "maintain");
    assert_eq!(quiet.len(), 0, "{quiet:?}");

    // And the new role and the removal each answer 204 and send their member event
    checked(&promoted, 204);
    assert_eq!(administers, "admin");
    checked(&same, 204);
    checked(&removed, 204);
    assert_eq!(gone, "");
    let actions: Vec<&str> = sent
        .iter()
        .map(|p| p["action"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(actions, ["edited", "removed"]);
    assert_eq!(sent[0]["changes"]["old_permission"]["from"], "write");
    assert_eq!(sent[0]["member"]["login"], "bob");
    assert_eq!(sent[1]["member"]["login"], "bob");
    assert_eq!(sent[1]["sender"]["login"], "alice");
}

#[tokio::test]
async fn a_personal_repository_invites_as_a_writer_and_refuses_its_owner() {
    // Given alice's private repository alice/notes
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);

    // When alice adds bob with a permission, adds him again, adds herself and an unknown login
    let first = put(
        &alice,
        &format!("{NOTES}/collaborators/bob"),
        &json!({"permission": "admin"}),
    )
    .await;
    let again = put(&alice, &format!("{NOTES}/collaborators/bob"), &json!({})).await;
    let herself = put(&alice, &format!("{NOTES}/collaborators/alice"), &json!({})).await;
    let nobody = put(&alice, &format!("{NOTES}/collaborators/nobody"), &json!({})).await;
    let invitations = checked(&alice.get(&format!("{NOTES}/invitations")).await, 200);

    // Then the permission is ignored, as the docs say, and the pending invitation is answered again
    let first = checked(&first, 201);
    assert_eq!(first["permissions"], "write");
    assert_eq!(checked(&again, 201)["id"], first["id"]);
    assert_eq!(
        ids(&invitations),
        vec![first["id"].as_i64().unwrap_or_default()]
    );

    // And the owner is refused with a custom Repository error, and an unknown login is not found
    let refused = checked(&herself, 422);
    assert_eq!(refused["errors"][0]["resource"], "Repository");
    assert_eq!(refused["errors"][0]["code"], "custom");
    checked(&nobody, 404);
}

#[tokio::test]
async fn an_admin_lists_changes_and_withdraws_an_invitation() {
    // Given alice's invitation of carol to acme/public, and bob, who is no admin of it
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let bob = user(&server, fixture::BOB_TOKEN);
    let carol = user(&server, fixture::CAROL_TOKEN);
    let invitation = checked(
        &put(&alice, &format!("{PUBLIC}/collaborators/carol"), &json!({})).await,
        201,
    );
    let one = format!("{PUBLIC}/invitations/{}", invitation["id"]);

    // When alice lists, changes the role, and deletes it, and bob lists
    let listed = checked(&alice.get(&format!("{PUBLIC}/invitations")).await, 200);
    let changed = alice
        .call_json(Method::PATCH, &one, &json!({"permissions": "maintain"}))
        .await;
    let seen = checked(&carol.get("user/repository_invitations").await, 200);
    let unknown_role = alice
        .call_json(Method::PATCH, &one, &json!({"permissions": "owner"}))
        .await;
    let refused = bob.get(&format!("{PUBLIC}/invitations")).await;
    let deleted = alice.call(Method::DELETE, &one).await;
    let after = checked(&alice.get(&format!("{PUBLIC}/invitations")).await, 200);
    let gone = alice
        .call_json(Method::PATCH, &one, &json!({"permissions": "read"}))
        .await;
    let accepted = carol
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", invitation["id"]),
        )
        .await;

    // Then the list held it, the change shows to the invitee, and the deletion ends it
    assert_eq!(listed[0]["permissions"], "write");
    assert_eq!(ids(&listed), ids(&seen));
    assert_eq!(checked(&changed, 200)["permissions"], "maintain");
    assert_eq!(seen[0]["permissions"], "maintain");
    checked(&unknown_role, 422);
    assert_eq!(refused.status.as_u16(), 403);
    checked(&deleted, 204);
    assert_eq!(ids(&after), Vec::<i64>::new());
    checked(&gone, 404);
    checked(&accepted, 404);
    assert_eq!(role(&server, fixture::CAROL).await, "");
}

#[tokio::test]
async fn an_invitee_declines_and_an_invitation_older_than_seven_days_cannot_be_accepted() {
    // Given an invitation of dave to acme/public made on 2020-01-01, which GitHub expires after
    // seven days, and a current one to alice/notes
    let server = start(vec![json!({
        "kind": "repository_invitation", "repository": "acme/public", "invitee": DAVE,
        "inviter": fixture::ALICE, "permission": "read", "created_at": "2020-01-01T00:00:00Z"})])
    .await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let dave = user(&server, DAVE_TOKEN);
    let carol = user(&server, fixture::CAROL_TOKEN);
    let current = checked(
        &put(&alice, &format!("{NOTES}/collaborators/{DAVE}"), &json!({})).await,
        201,
    );

    // When dave lists, accepts the old one, carol declines dave's current one, and dave declines it
    let listed = checked(&dave.get("user/repository_invitations").await, 200);
    let old = listed
        .as_array()
        .and_then(|l| {
            l.iter()
                .find(|i| i["repository"]["full_name"] == "acme/public")
        })
        .cloned()
        .unwrap_or_default();
    let late = dave
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", old["id"]),
        )
        .await;
    let not_hers = carol
        .call(
            Method::DELETE,
            &format!("user/repository_invitations/{}", current["id"]),
        )
        .await;
    let declined = dave
        .call(
            Method::DELETE,
            &format!("user/repository_invitations/{}", current["id"]),
        )
        .await;
    let left = checked(&dave.get("user/repository_invitations").await, 200);

    // Then the old one is listed as expired and refused, and only the invitee declines
    assert_eq!(listed.as_array().map(Vec::len), Some(2));
    assert_eq!(old["expired"], true);
    assert_eq!(old["created_at"], "2020-01-01T00:00:00Z");
    assert_eq!(current["expired"], false);
    checked(&late, 404);
    checked(&not_hers, 404);
    checked(&declined, 204);
    assert_eq!(ids(&left), vec![old["id"].as_i64().unwrap_or_default()]);
    assert_eq!(role(&server, DAVE).await, "");
}

#[tokio::test]
async fn removing_a_collaborator_cancels_the_invitations_they_sent() {
    // Given carol, an admin collaborator of acme/public by an accepted invitation, who invites dave
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let carol = user(&server, fixture::CAROL_TOKEN);
    let invitation = checked(
        &put(
            &alice,
            &format!("{PUBLIC}/collaborators/carol"),
            &json!({"permission": "admin"}),
        )
        .await,
        201,
    );
    checked(
        &carol
            .call(
                Method::PATCH,
                &format!("user/repository_invitations/{}", invitation["id"]),
            )
            .await,
        204,
    );
    let sent = checked(
        &put(
            &carol,
            &format!("{PUBLIC}/collaborators/{DAVE}"),
            &json!({}),
        )
        .await,
        201,
    );

    // When alice removes carol
    let removed = alice
        .call(Method::DELETE, &format!("{PUBLIC}/collaborators/carol"))
        .await;
    let left = checked(&alice.get(&format!("{PUBLIC}/invitations")).await, 200);

    // Then carol's invitation of dave is gone with her
    assert_eq!(sent["inviter"]["login"], "carol");
    checked(&removed, 204);
    assert_eq!(ids(&left), Vec::<i64>::new());
    assert_eq!(role(&server, fixture::CAROL).await, "");

    // And her acceptance as an admin and her removal sent member added and removed
    let events = deliveries(&server, "member").await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0]["action"], "added");
    assert_eq!(events[0]["changes"]["permission"]["to"], "admin");
    assert_eq!(events[1]["action"], "removed");
    assert_eq!(events[1]["member"]["login"], "carol");
}

#[tokio::test]
async fn an_admin_creates_lists_reads_and_deletes_deploy_keys() {
    // Given alice, an owner of acme, and carol, who only reads acme/private
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let carol = user(&server, fixture::CAROL_TOKEN);
    let keys = format!("{PUBLIC}/keys");

    // When alice adds a read-only key with a comment and a key with GitHub's defaults
    let created = alice
        .post(
            &keys,
            &json!({"title": "ci", "key": format!("{KEY_ONE} ci@example"), "read_only": true}),
        )
        .await;
    let first = checked(&created, 201);
    let second = checked(
        &alice
            .post(&keys, &json!({"key": format!("{KEY_TWO} deploy@host")}))
            .await,
        201,
    );
    let listed = checked(&alice.get(&keys).await, 200);
    let one = format!("{keys}/{}", first["id"]);
    let read = checked(&alice.get(&one).await, 200);
    let hidden = carol.get("repos/acme/private/keys").await;
    let no_role = user(&server, fixture::BOB_TOKEN).get(&keys).await;
    let not_a_number = alice.get(&format!("{keys}/abc")).await;
    let deleted = alice.call(Method::DELETE, &one).await;
    let gone = alice.get(&one).await;
    let sent = deliveries(&server, "deploy_key").await;

    // Then the answer is GitHub's deploy key, without the comment, at its Location
    assert_eq!(created.header("location"), first["url"]);
    assert_eq!(first["key"], KEY_ONE);
    assert_eq!(first["title"], "ci");
    assert_eq!(first["read_only"], true);
    assert_eq!(first["verified"], true);
    assert_eq!(first["added_by"], "alice");
    assert_eq!(first["last_used"], Value::Null);
    assert_eq!(second["read_only"], false);
    assert_eq!(second["title"], "deploy@host");
    assert_eq!(ids(&listed), ids(&json!([first, second])));
    assert_eq!(read, first);

    // And a reader without admin, a key ID that is not a number, and a deleted key are not found
    checked(&hidden, 404);
    checked(&no_role, 404);
    assert_eq!(
        hidden.json()["documentation_url"],
        "https://docs.github.com/rest/deploy-keys/deploy-keys#list-deploy-keys"
    );
    checked(&not_a_number, 404);
    checked(&deleted, 204);
    checked(&gone, 404);

    // And each write sent its deploy_key event with the key
    let actions: Vec<(&str, &Value)> = sent
        .iter()
        .map(|p| (p["action"].as_str().unwrap_or_default(), &p["key"]["id"]))
        .collect();
    assert_eq!(
        actions,
        [
            ("created", &first["id"]),
            ("created", &second["id"]),
            ("deleted", &first["id"])
        ]
    );
    assert_eq!(sent[0]["sender"]["login"], "alice");
}

#[tokio::test]
async fn a_deploy_key_must_be_a_new_openssh_public_key() {
    // Given a key already on acme/public
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    checked(
        &alice
            .post(&format!("{PUBLIC}/keys"), &json!({"key": KEY_ONE}))
            .await,
        201,
    );

    // When alice adds the same key to alice/notes, a private key header, no key, and a new key
    // with a read_only of null, which the pinned request schema gives only as a boolean
    let null_access = alice
        .post(
            &format!("{NOTES}/keys"),
            &json!({"key": KEY_TWO, "read_only": null}),
        )
        .await;
    let reused = alice
        .post(
            &format!("{NOTES}/keys"),
            &json!({"key": format!("{KEY_ONE} other comment")}),
        )
        .await;
    let invalid = alice
        .post(
            &format!("{NOTES}/keys"),
            &json!({"key": "-----BEGIN OPENSSH PRIVATE KEY-----"}),
        )
        .await;
    let missing = alice
        .post(&format!("{NOTES}/keys"), &json!({"title": "none"}))
        .await;
    let listed = checked(&alice.get(&format!("{NOTES}/keys")).await, 200);

    // Then each is refused with GitHub's PublicKey key error or a missing field, and nothing is added
    for refused in [&reused, &invalid] {
        let body = checked(refused, 422);
        assert_eq!(body["errors"][0]["resource"], "PublicKey");
        assert_eq!(body["errors"][0]["field"], "key");
        assert_eq!(body["errors"][0]["code"], "custom");
        assert_eq!(
            body["documentation_url"],
            "https://docs.github.com/rest/deploy-keys/deploy-keys#create-a-deploy-key"
        );
    }
    checked(&missing, 422);
    checked(&null_access, 422);
    assert_eq!(ids(&listed), Vec::<i64>::new());
}

#[tokio::test]
async fn a_seeded_deploy_key_keeps_the_use_github_recorded() {
    // Given a deploy key seeded on acme/public with its last use and the user who added it
    let server = start(vec![json!({
        "kind": "deploy_key", "repository": "acme/public", "key": KEY_THREE, "title": "mirror",
        "read_only": true, "added_by": fixture::BOB, "created_at": "2026-01-02T03:04:05Z",
        "last_used": "2026-02-03T04:05:06Z"})])
    .await;
    let alice = user(&server, fixture::ALICE_TOKEN);

    // When alice lists the keys
    let listed = checked(&alice.get(&format!("{PUBLIC}/keys")).await, 200);

    // Then the key has the seeded values, and the seed sent no webhook
    assert_eq!(listed[0]["title"], "mirror");
    assert_eq!(listed[0]["added_by"], "bob");
    assert_eq!(listed[0]["created_at"], "2026-01-02T03:04:05Z");
    assert_eq!(listed[0]["last_used"], "2026-02-03T04:05:06Z");
    assert_eq!(deliveries(&server, "deploy_key").await.len(), 0);
}

#[tokio::test]
async fn an_installation_without_administration_is_refused_and_a_hidden_repository_is_not_found() {
    // Given an installation on acme/public without the administration permission, alice's
    // invitation and key there, and bob, who cannot see acme/private
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let app = user(&server, INSTALLATION_TOKEN);
    let bob = user(&server, fixture::BOB_TOKEN);
    let invitation = checked(
        &put(&alice, &format!("{PUBLIC}/collaborators/carol"), &json!({})).await,
        201,
    );
    let key = checked(
        &alice
            .post(&format!("{PUBLIC}/keys"), &json!({"key": KEY_ONE}))
            .await,
        201,
    );
    let calls = |repo: &str| {
        vec![
            (
                Method::PUT,
                format!("repos/{repo}/collaborators/dave"),
                Some(json!({})),
            ),
            (
                Method::DELETE,
                format!("repos/{repo}/collaborators/carol"),
                None,
            ),
            (Method::GET, format!("repos/{repo}/invitations"), None),
            (
                Method::PATCH,
                format!("repos/{repo}/invitations/{}", invitation["id"]),
                Some(json!({"permissions": "read"})),
            ),
            (
                Method::DELETE,
                format!("repos/{repo}/invitations/{}", invitation["id"]),
                None,
            ),
            (Method::GET, format!("repos/{repo}/keys"), None),
            (
                Method::POST,
                format!("repos/{repo}/keys"),
                Some(json!({"key": KEY_TWO})),
            ),
            (
                Method::GET,
                format!("repos/{repo}/keys/{}", key["id"]),
                None,
            ),
            (
                Method::DELETE,
                format!("repos/{repo}/keys/{}", key["id"]),
                None,
            ),
        ]
    };

    // When the installation calls each operation on acme/public, and bob on acme/private
    let mut refused = Vec::new();
    for (method, path, body) in calls("acme/public") {
        let answer = match &body {
            Some(body) => app.call_json(method.clone(), &path, body).await,
            None => app.call(method.clone(), &path).await,
        };
        refused.push((method, path, answer));
    }
    let mut hidden = Vec::new();
    for (method, path, body) in calls("acme/private") {
        let answer = match &body {
            Some(body) => bob.call_json(method.clone(), &path, body).await,
            None => bob.call(method.clone(), &path).await,
        };
        hidden.push((method, path, answer));
    }

    // Then each is a 403 naming the administration permission, and each hidden one a 404
    for (method, path, answer) in &refused {
        assert_eq!(answer.status.as_u16(), 403, "{method} {path}");
        assert!(
            answer
                .header("x-accepted-github-permissions")
                .contains("administration="),
            "{method} {path}"
        );
    }
    for (method, path, answer) in &hidden {
        assert_eq!(answer.status.as_u16(), 404, "{method} {path}");
    }
}

#[tokio::test]
async fn an_app_user_token_without_administration_cannot_manage_its_users_invitations() {
    // Given carol's invitation to acme/public, and her token of an App without administration
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let invitation = checked(
        &put(&alice, &format!("{PUBLIC}/collaborators/carol"), &json!({})).await,
        201,
    );
    let one = format!("user/repository_invitations/{}", invitation["id"]);
    let app_user = user(&server, APP_USER_TOKEN);

    // When the App's token lists, accepts and declines carol's invitations
    let answers = [
        app_user.get("user/repository_invitations").await,
        app_user.call(Method::PATCH, &one).await,
        app_user.call(Method::DELETE, &one).await,
    ];
    let left = checked(
        &user(&server, fixture::CAROL_TOKEN)
            .get("user/repository_invitations")
            .await,
        200,
    );

    // Then each is a 403 naming the administration permission, and the invitation stays
    for answer in &answers {
        assert_eq!(answer.status.as_u16(), 403);
        assert!(
            answer
                .header("x-accepted-github-permissions")
                .contains("administration="),
            "{}",
            String::from_utf8_lossy(&answer.body)
        );
    }
    assert_eq!(ids(&left), ids(&json!([invitation])));
}

#[tokio::test]
async fn an_invitation_to_an_archived_repository_cannot_be_accepted() {
    // Given carol's invitation to acme/public, which is then archived
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let invitation = checked(
        &put(&alice, &format!("{PUBLIC}/collaborators/carol"), &json!({})).await,
        201,
    );
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let repo = tx
                .table::<Repos>()
                .get(fixture::PUBLIC_REPO_ID)
                .cloned()
                .ok_or_else(hubdouble_model::ApiError::not_found)?;
            let mut archived = (*repo).clone();
            archived.archived = true;
            tx.table_mut::<Repos>().replace(archived)?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("archive the repository: {e}"));

    // When carol accepts it
    let accepted = user(&server, fixture::CAROL_TOKEN)
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", invitation["id"]),
        )
        .await;

    // Then the archived repository refuses the write, as it refuses every write, and grants no role
    checked(&accepted, 403);
    assert_eq!(role(&server, fixture::CAROL).await, "");
    assert_eq!(deliveries(&server, "member").await.len(), 0);
}

#[tokio::test]
async fn a_direct_grant_withdraws_the_pending_invitation_of_that_user() {
    // Given an admin invitation of carol to acme/public, after which carol joins acme
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let path = format!("{PUBLIC}/collaborators/carol");
    let invitation = checked(
        &put(&alice, &path, &json!({"permission": "admin"})).await,
        201,
    );
    checked(
        &server
            .admin(
                Method::POST,
                "org_membership",
                Some(&json!({"org": fixture::ORG, "login": fixture::CAROL})),
            )
            .await,
        201,
    );

    // When alice adds carol, now a member, as a reader, and carol accepts the old invitation
    let added = put(&alice, &path, &json!({"permission": "pull"})).await;
    let listed = checked(&alice.get(&format!("{PUBLIC}/invitations")).await, 200);
    let accepted = user(&server, fixture::CAROL_TOKEN)
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", invitation["id"]),
        )
        .await;

    // Then carol keeps the read role she was given last
    checked(&added, 204);
    assert_eq!(ids(&listed), Vec::<i64>::new());
    checked(&accepted, 404);
    assert_eq!(role(&server, fixture::CAROL).await, "read");
}

#[tokio::test]
async fn adding_again_after_an_invitation_expired_makes_a_new_invitation() {
    // Given dave's invitation to acme/public made on 2020-01-01, which has expired
    let server = start(vec![json!({
        "kind": "repository_invitation", "repository": "acme/public", "invitee": DAVE,
        "inviter": fixture::ALICE, "created_at": "2020-01-01T00:00:00Z"})])
    .await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let dave = user(&server, DAVE_TOKEN);
    let old = checked(&dave.get("user/repository_invitations").await, 200);

    // When alice adds dave again and dave accepts what she got back
    let fresh = checked(
        &put(
            &alice,
            &format!("{PUBLIC}/collaborators/{DAVE}"),
            &json!({}),
        )
        .await,
        201,
    );
    let listed = checked(&dave.get("user/repository_invitations").await, 200);
    let accepted = dave
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", fresh["id"]),
        )
        .await;

    // Then the new invitation replaced the expired one and can be accepted
    assert_eq!(old[0]["expired"], true);
    assert_ne!(fresh["id"], old[0]["id"]);
    assert_eq!(fresh["expired"], false);
    assert_eq!(ids(&listed), ids(&json!([fresh])));
    checked(&accepted, 204);
    assert_eq!(role(&server, DAVE).await, "write");
}

#[tokio::test]
async fn an_installation_with_only_private_repository_invitations_lists_invitations() {
    // Given an App installed on acme/public with private_repository_invitations read and no
    // administration, which GitHub's access data accepts for listing invitations, and an invitation
    let permissions = json!({"private_repository_invitations": "read", "metadata": "read"});
    let server = start(vec![
        json!({"kind": "app", "id": 4030, "slug": "invitations-app", "owner": fixture::ORG,
               "public_key": fixture::APP_PUBLIC_KEY, "permissions": permissions, "events": []}),
        json!({"kind": "installation", "id": 5030, "app": "invitations-app",
               "account": fixture::ORG, "repositories": [fixture::PUBLIC_REPO],
               "permissions": permissions}),
    ])
    .await;
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: "ghs_invitations_reader".to_owned(),
                kind: TokenKind::Installation,
                app_id: Some(4030),
                installation_id: Some(5030),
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
    let invitation = checked(
        &put(
            &user(&server, fixture::ALICE_TOKEN),
            &format!("{PUBLIC}/collaborators/carol"),
            &json!({}),
        )
        .await,
        201,
    );

    // When the installation lists the invitations and tries to delete one
    let reader = user(&server, "ghs_invitations_reader");
    let listed = reader.get(&format!("{PUBLIC}/invitations")).await;
    let deleted = reader
        .call(
            Method::DELETE,
            &format!("{PUBLIC}/invitations/{}", invitation["id"]),
        )
        .await;

    // Then the list answers and the write, which needs administration, is refused
    assert_eq!(ids(&checked(&listed, 200)), ids(&json!([invitation])));
    assert_eq!(deleted.status.as_u16(), 403);
}

#[tokio::test]
async fn a_public_repo_token_cannot_see_or_accept_an_invitation_to_a_private_repository() {
    // Given carol's invitation to alice's private alice/notes, and two classic tokens of carol,
    // one with only public_repo and one with repo:invite, the scope GitHub names for invitations
    let server = start(vec![
        json!({"kind": "token", "user": fixture::CAROL, "token": "ghp_carol_public_repo_only",
               "scopes": ["public_repo"]}),
        json!({"kind": "token", "user": fixture::CAROL, "token": "ghp_carol_repo_invite_only",
               "scopes": ["repo:invite"]}),
    ])
    .await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let invitation = checked(
        &put(&alice, &format!("{NOTES}/collaborators/carol"), &json!({})).await,
        201,
    );
    let one = format!("user/repository_invitations/{}", invitation["id"]);
    let public_only = user(&server, "ghp_carol_public_repo_only");
    let invite_only = user(&server, "ghp_carol_repo_invite_only");

    // When each token lists carol's invitations and accepts this one
    let hidden = checked(&public_only.get("user/repository_invitations").await, 200);
    let refused = public_only.call(Method::PATCH, &one).await;
    let shown = checked(&invite_only.get("user/repository_invitations").await, 200);
    let accepted = invite_only.call(Method::PATCH, &one).await;

    // Then only the repo:invite token sees and accepts it
    assert_eq!(ids(&hidden), Vec::<i64>::new());
    checked(&refused, 404);
    assert_eq!(ids(&shown), ids(&json!([invitation])));
    checked(&accepted, 204);
}

#[tokio::test]
async fn a_personal_repository_invitation_stays_a_write_invitation() {
    // Given alice's invitation of bob to her personal alice/notes
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let invitation = checked(
        &put(&alice, &format!("{NOTES}/collaborators/bob"), &json!({})).await,
        201,
    );

    // When alice changes its role to read
    let changed = alice
        .call_json(
            Method::PATCH,
            &format!("{NOTES}/invitations/{}", invitation["id"]),
            &json!({"permissions": "read"}),
        )
        .await;

    // Then it stays write, the only role a personal repository grants a collaborator
    assert_eq!(checked(&changed, 200)["permissions"], "write");
}

#[tokio::test]
async fn accepting_an_invitation_keeps_a_role_given_directly_since() {
    // Given carol's admin invitation to acme/public, after which the admin API makes her a reader
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let invitation = checked(
        &put(
            &alice,
            &format!("{PUBLIC}/collaborators/carol"),
            &json!({"permission": "admin"}),
        )
        .await,
        201,
    );
    checked(
        &server
            .admin(
                Method::PUT,
                "repository/acme/public/collaborators/carol",
                Some(&json!({"permission": "read"})),
            )
            .await,
        204,
    );

    // When carol accepts the older invitation
    let accepted = user(&server, fixture::CAROL_TOKEN)
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", invitation["id"]),
        )
        .await;

    // Then the invitation is used up and carol keeps the newer read role
    checked(&accepted, 204);
    assert_eq!(role(&server, fixture::CAROL).await, "read");
    assert_eq!(
        ids(&checked(
            &alice.get(&format!("{PUBLIC}/invitations")).await,
            200
        )),
        Vec::<i64>::new()
    );
}

#[tokio::test]
async fn an_empty_list_past_its_first_page_has_no_link() {
    // Given acme/public with no invitation and no deploy key
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);

    // When alice reads page 2 of each list
    let answers = [
        alice
            .get(&format!("{PUBLIC}/invitations?per_page=1&page=2"))
            .await,
        alice.get(&format!("{PUBLIC}/keys?per_page=1&page=2")).await,
    ];

    // Then each is an empty page without a Link header, as live GitHub answers
    for answer in &answers {
        assert_eq!(checked(answer, 200), json!([]));
        assert_eq!(answer.header("link"), "");
    }
}

#[tokio::test]
async fn removing_a_user_without_a_direct_role_keeps_the_invitations_they_sent() {
    // Given alice, an owner of acme without a direct role on acme/public, who invited carol
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let invitation = checked(
        &put(&alice, &format!("{PUBLIC}/collaborators/carol"), &json!({})).await,
        201,
    );

    // When alice is removed as a collaborator of acme/public
    let removed = alice
        .call(Method::DELETE, &format!("{PUBLIC}/collaborators/alice"))
        .await;
    let listed = checked(&alice.get(&format!("{PUBLIC}/invitations")).await, 200);

    // Then the removal changes nothing: carol's invitation stays and no member event goes out
    checked(&removed, 204);
    assert_eq!(ids(&listed), ids(&json!([invitation])));
    assert_eq!(deliveries(&server, "member").await.len(), 0);
}

#[tokio::test]
async fn an_org_repository_takes_permission_aliases_and_refuses_an_unknown_one() {
    // Given alice, an owner of acme, and bob, a member of acme
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let path = format!("{PUBLIC}/collaborators/bob");

    // When alice adds bob with the role name read, then with a permission GitHub does not name
    let read = put(&alice, &path, &json!({"permission": "read"})).await;
    let unknown = put(&alice, &path, &json!({"permission": "owner"})).await;

    // Then read is the pull role, and the unknown one is refused without a change
    checked(&read, 204);
    let refused = checked(&unknown, 422);
    assert_eq!(refused["errors"][0]["field"], "permission");
    assert_eq!(role(&server, fixture::BOB).await, "read");
}

#[tokio::test]
async fn a_deploy_key_names_its_adder_by_the_current_login() {
    // Given a key alice added to acme/public
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let key = checked(
        &alice
            .post(&format!("{PUBLIC}/keys"), &json!({"key": KEY_ONE}))
            .await,
        201,
    );

    // When alice's login changes to alice-renamed
    checked(
        &server
            .admin(
                Method::PATCH,
                "installation-target/alice",
                Some(&json!({"login": "alice-renamed"})),
            )
            .await,
        200,
    );
    let read = checked(
        &alice.get(&format!("{PUBLIC}/keys/{}", key["id"])).await,
        200,
    );

    // Then the key names the account by its new login
    assert_eq!(key["added_by"], "alice");
    assert_eq!(read["added_by"], "alice-renamed");
}

fn rsa_line(modulus_bytes: usize) -> String {
    use base64::Engine as _;
    let mut modulus = vec![0, 0xc5];
    modulus.extend(vec![0x3b; modulus_bytes - 1]);
    let mut blob = Vec::new();
    for field in [&b"ssh-rsa"[..], &[1, 0, 1], &modulus] {
        let length = u32::try_from(field.len()).unwrap_or_default();
        blob.extend_from_slice(&length.to_be_bytes());
        blob.extend_from_slice(field);
    }
    format!(
        "ssh-rsa {}",
        base64::engine::general_purpose::STANDARD.encode(blob)
    )
}

#[tokio::test]
async fn an_rsa_deploy_key_needs_at_least_3072_bits_from_2026_10_14() {
    // Given alice, an owner of acme, RSA public keys of 2048 and 3072 bits with exponent 65537,
    // and the server's clock on 2026-10-14, when GitHub's minimum took effect
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let keys = format!("{PUBLIC}/keys");
    let cutoff = Timestamp::parse("2026-10-14T00:00:00Z")
        .unwrap_or_else(|e| panic!("parse the cutoff: {e:?}"));
    server.clock.set(cutoff);

    // When alice adds each, and the admin API imports a 2040-bit key made in 2019
    let short = alice.post(&keys, &json!({"key": rsa_line(256)})).await;
    let long = alice.post(&keys, &json!({"key": rsa_line(384)})).await;
    let old = server
        .admin(
            Method::POST,
            "deploy_key",
            Some(&json!({"repository": "acme/public", "key": rsa_line(255),
                         "added_by": fixture::ALICE, "created_at": "2019-04-02T17:37:07Z"})),
        )
        .await;

    // Then GitHub's PublicKey key error refuses the new 2048-bit key, as GitHub refuses RSA keys
    // under 3072 bits uploaded from 2026-10-14, the 3072-bit key is added, and the key from
    // before that date is kept
    let refused = checked(&short, 422);
    assert_eq!(refused["errors"][0]["resource"], "PublicKey");
    assert_eq!(refused["errors"][0]["field"], "key");
    assert_eq!(refused["errors"][0]["code"], "custom");
    checked(&long, 201);
    assert_eq!(
        old.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&old.body)
    );
}

#[tokio::test]
async fn an_app_user_token_reaches_only_invitations_where_its_app_is_installed() {
    // Given carol's invitation to acme/public, and her user token of an App with administration
    // that is installed on carol's own account only
    let server = start(vec![
        json!({"kind": "app", "id": 4040, "slug": "personal-app", "owner": fixture::CAROL,
               "public_key": fixture::APP_PUBLIC_KEY,
               "permissions": {"administration": "write", "metadata": "read"}, "events": []}),
        json!({"kind": "installation", "id": 5040, "app": "personal-app",
               "account": fixture::CAROL}),
    ])
    .await;
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: "ghu_carol_of_a_personal_app".to_owned(),
                kind: TokenKind::User,
                app_id: Some(4040),
                installation_id: None,
                user_id: Some(fixture::CAROL_ID),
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
        .unwrap_or_else(|e| panic!("insert the user token: {e}"));
    let alice = user(&server, fixture::ALICE_TOKEN);
    let to_carol = checked(
        &put(&alice, &format!("{PUBLIC}/collaborators/carol"), &json!({})).await,
        201,
    );
    let app_user = user(&server, "ghu_carol_of_a_personal_app");

    // When the App's token lists carol's invitations and accepts the one to acme/public
    let listed = checked(&app_user.get("user/repository_invitations").await, 200);
    let accepted = app_user
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", to_carol["id"]),
        )
        .await;

    // Then it sees and accepts nothing in acme, where its App is not installed
    assert_eq!(ids(&listed), Vec::<i64>::new());
    checked(&accepted, 404);
    assert_eq!(role(&server, fixture::CAROL).await, "");
}

#[tokio::test]
async fn an_invitation_to_an_archived_repository_cannot_be_declined() {
    // Given carol's invitation to acme/public, which is then archived
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let invitation = checked(
        &put(&alice, &format!("{PUBLIC}/collaborators/carol"), &json!({})).await,
        201,
    );
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let repo = tx
                .table::<Repos>()
                .get(fixture::PUBLIC_REPO_ID)
                .cloned()
                .ok_or_else(hubdouble_model::ApiError::not_found)?;
            let mut archived = (*repo).clone();
            archived.archived = true;
            tx.table_mut::<Repos>().replace(archived)?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("archive the repository: {e}"));

    // When carol declines it
    let carol = user(&server, fixture::CAROL_TOKEN);
    let declined = carol
        .call(
            Method::DELETE,
            &format!("user/repository_invitations/{}", invitation["id"]),
        )
        .await;
    let left = checked(&carol.get("user/repository_invitations").await, 200);

    // Then the archived repository refuses the write and keeps the invitation
    checked(&declined, 403);
    assert_eq!(ids(&left), ids(&json!([invitation])));
}

#[tokio::test]
async fn a_seeded_invitation_to_a_personal_repository_is_a_write_invitation() {
    // Given alice's personal repository alice/notes
    let server = start(vec![]).await;

    // When the admin API invites bob there as an admin, and as a writer
    let admin = server
        .admin(
            Method::POST,
            "repository_invitation",
            Some(
                &json!({"repository": "alice/notes", "invitee": fixture::BOB,
                         "permission": "admin"}),
            ),
        )
        .await;
    let write = server
        .admin(
            Method::POST,
            "repository_invitation",
            Some(
                &json!({"repository": "alice/notes", "invitee": fixture::BOB,
                         "permission": "write"}),
            ),
        )
        .await;

    // Then only the write invitation is made, the one role of a personal repository's collaborator
    assert_eq!(admin.status.as_u16(), 422);
    assert_eq!(write.status.as_u16(), 201);
    let listed = checked(
        &user(&server, fixture::BOB_TOKEN)
            .get("user/repository_invitations")
            .await,
        200,
    );
    assert_eq!(listed[0]["permissions"], "write");
}

fn sso(server: &TestServer, user_id: i64) {
    server
        .server
        .services()
        .store
        .update_quiet(|tx| hubdouble_auth::record_sso(tx, user_id, fixture::SSO_ORG_ID))
        .unwrap_or_else(|e| panic!("record SSO: {e}"));
}

fn app_user_token(server: &TestServer, token: &str, app_id: i64) {
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: token.to_owned(),
                kind: TokenKind::User,
                app_id: Some(app_id),
                installation_id: None,
                user_id: Some(fixture::CAROL_ID),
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
        .unwrap_or_else(|e| panic!("insert the user token: {e}"));
}

#[tokio::test]
async fn an_app_user_token_needs_its_installation_to_grant_administration_and_be_active() {
    // Given carol's invitation to acme/public, and two Apps with administration write: one
    // installed on acme with administration read only, one installed with write but suspended
    let app = |id: i64, slug: &str| {
        json!({"kind": "app", "id": id, "slug": slug, "owner": fixture::CAROL,
               "public_key": fixture::APP_PUBLIC_KEY,
               "permissions": {"administration": "write", "metadata": "read"}, "events": []})
    };
    let server = start(vec![
        app(4050, "reader-app"),
        app(4060, "suspended-app"),
        json!({"kind": "installation", "id": 5050, "app": "reader-app", "account": fixture::ORG,
               "permissions": {"administration": "read", "metadata": "read"}}),
        json!({"kind": "installation", "id": 5060, "app": "suspended-app",
               "account": fixture::ORG, "suspended": true}),
    ])
    .await;
    app_user_token(&server, "ghu_carol_of_a_reading_app", 4050);
    app_user_token(&server, "ghu_carol_of_a_suspended_app", 4060);
    let invitation = checked(
        &put(
            &user(&server, fixture::ALICE_TOKEN),
            &format!("{PUBLIC}/collaborators/carol"),
            &json!({}),
        )
        .await,
        201,
    );
    let one = format!("user/repository_invitations/{}", invitation["id"]);
    let reader = user(&server, "ghu_carol_of_a_reading_app");
    let suspended = user(&server, "ghu_carol_of_a_suspended_app");

    // When each token lists carol's invitations and accepts the one to acme/public
    let read_list = checked(&reader.get("user/repository_invitations").await, 200);
    let read_accept = reader.call(Method::PATCH, &one).await;
    let suspended_list = checked(&suspended.get("user/repository_invitations").await, 200);
    let suspended_accept = suspended.call(Method::PATCH, &one).await;

    // Then the reading installation lists it but its acceptance is the 403 of a missing grant,
    // naming administration write, the suspended one does neither, and carol has no role
    assert_eq!(ids(&read_list), ids(&json!([invitation])));
    checked(&read_accept, 403);
    assert_eq!(
        read_accept.header("x-accepted-github-permissions"),
        "administration=write"
    );
    assert_eq!(ids(&suspended_list), Vec::<i64>::new());
    checked(&suspended_accept, 404);
    assert_eq!(role(&server, fixture::CAROL).await, "");
}

#[tokio::test]
async fn a_scoped_app_user_token_reaches_only_the_invitations_of_its_repositories() {
    // Given dave's invitations to acme/public and acme/other, an App with administration write
    // installed on all of acme and on dave's own account, and two of dave's user tokens of it:
    // one scoped to the acme installation and acme/public, one scoped to dave's account
    let server = start(vec![
        json!({"kind": "app", "id": 4070, "slug": "scoped-app", "owner": fixture::CAROL,
               "public_key": fixture::APP_PUBLIC_KEY,
               "permissions": {"administration": "write", "metadata": "read"}, "events": []}),
        json!({"kind": "installation", "id": 5070, "app": "scoped-app", "account": fixture::ORG,
               "permissions": {"administration": "write", "metadata": "read"}}),
        json!({"kind": "installation", "id": 5071, "app": "scoped-app", "account": DAVE,
               "permissions": {"administration": "write", "metadata": "read"}}),
        json!({"kind": "repository", "owner": fixture::ORG, "name": "other",
               "visibility": "private", "files": {"README.md": "# other\n"}}),
    ])
    .await;
    let scoped_token = |token: &str, installation_id: i64, repo_ids: Option<Vec<i64>>| Token {
        id: 0,
        token: token.to_owned(),
        kind: TokenKind::User,
        app_id: Some(4070),
        installation_id: Some(installation_id),
        user_id: Some(1004),
        repo_ids,
        permissions: BTreeMap::from([("administration".to_owned(), Access::Write)]),
        scopes: Vec::new(),
        expires_at: None,
        revoked: false,
        owner_seeded: false,
        created_at: Timestamp::SEED,
    };
    for token in [
        scoped_token(
            "ghu_dave_scoped_to_public",
            5070,
            Some(vec![fixture::PUBLIC_REPO_ID]),
        ),
        scoped_token("ghu_dave_scoped_to_himself", 5071, None),
    ] {
        server
            .server
            .services()
            .store
            .update_quiet(|tx| {
                let id = tx.next_id();
                tx.table_mut::<Tokens>().insert(Token { id, ..token })?;
                Ok(())
            })
            .unwrap_or_else(|e| panic!("insert the scoped user token: {e}"));
    }
    let alice = user(&server, fixture::ALICE_TOKEN);
    let to_public = checked(
        &put(&alice, &format!("{PUBLIC}/collaborators/dave"), &json!({})).await,
        201,
    );
    let to_other = checked(
        &put(&alice, "repos/acme/other/collaborators/dave", &json!({})).await,
        201,
    );
    let scoped = user(&server, "ghu_dave_scoped_to_public");
    let elsewhere = user(&server, "ghu_dave_scoped_to_himself");

    // When the token scoped to dave's account lists dave's invitations and accepts the one to
    // acme/public, and the token scoped to acme/public lists them and accepts each
    let elsewhere_listed = checked(&elsewhere.get("user/repository_invitations").await, 200);
    let elsewhere_accepted = elsewhere
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", to_public["id"]),
        )
        .await;
    let listed = checked(&scoped.get("user/repository_invitations").await, 200);
    let outside = scoped
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", to_other["id"]),
        )
        .await;
    let inside = scoped
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", to_public["id"]),
        )
        .await;

    // Then the token scoped to dave's account sees and accepts nothing in acme, as a scoped
    // token is limited to "the user or organization to scope the user access token to", and the
    // other sees and accepts only the invitation to acme/public, as a scoped token names "which
    // repositories the token can access"
    assert_eq!(ids(&elsewhere_listed), Vec::<i64>::new());
    checked(&elsewhere_accepted, 404);
    assert_eq!(ids(&listed), ids(&json!([to_public])));
    checked(&outside, 404);
    checked(&inside, 204);
}

#[tokio::test]
async fn a_scoped_app_user_token_accepts_an_invitation_only_with_its_own_administration_write() {
    // Given dave's invitation to acme/public, an App with administration write installed on
    // all of acme, and dave's user token of it scoped to acme/public with administration read
    let server = start(vec![
        json!({"kind": "app", "id": 4071, "slug": "reader-app", "owner": fixture::CAROL,
               "public_key": fixture::APP_PUBLIC_KEY,
               "permissions": {"administration": "write", "metadata": "read"}, "events": []}),
        json!({"kind": "installation", "id": 5072, "app": "reader-app", "account": fixture::ORG,
               "permissions": {"administration": "write", "metadata": "read"}}),
    ])
    .await;
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: "ghu_dave_scoped_to_read".to_owned(),
                kind: TokenKind::User,
                app_id: Some(4071),
                installation_id: Some(5072),
                user_id: Some(1004),
                repo_ids: Some(vec![fixture::PUBLIC_REPO_ID]),
                permissions: BTreeMap::from([("administration".to_owned(), Access::Read)]),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("insert the scoped user token: {e}"));
    let alice = user(&server, fixture::ALICE_TOKEN);
    let invitation = checked(
        &put(&alice, &format!("{PUBLIC}/collaborators/dave"), &json!({})).await,
        201,
    );
    let scoped = user(&server, "ghu_dave_scoped_to_read");

    // When the token lists dave's invitations and accepts the one to acme/public
    let listed = checked(&scoped.get("user/repository_invitations").await, 200);
    let accepted = scoped
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", invitation["id"]),
        )
        .await;

    // Then it sees the invitation but may not accept it, as a scoped token holds the
    // permissions it was given and no more than its installation's: the acceptance answers
    // 403 naming administration write
    assert_eq!(ids(&listed), ids(&json!([invitation])));
    checked(&accepted, 403);
    assert_eq!(
        accepted.header("x-accepted-github-permissions"),
        "administration=write"
    );
}

#[tokio::test]
async fn an_admin_invitation_to_a_repository_moved_to_a_person_grants_write() {
    // Given dave's admin invitation to acme/public, after which the repository moves to alice
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let invitation = checked(
        &put(
            &alice,
            &format!("{PUBLIC}/collaborators/{DAVE}"),
            &json!({"permission": "admin"}),
        )
        .await,
        201,
    );
    let moved = server
        .admin(
            Method::PATCH,
            "repos/acme/public",
            Some(&json!({"owner": fixture::ALICE})),
        )
        .await;
    assert!(
        moved.status.is_success(),
        "{}",
        String::from_utf8_lossy(&moved.body)
    );

    // When alice reads and updates the invitation and dave lists and accepts it
    let one = format!("repos/alice/public/invitations/{}", invitation["id"]);
    let updated = checked(
        &alice
            .call_json(Method::PATCH, &one, &json!({"permissions": "admin"}))
            .await,
        200,
    );
    let dave = user(&server, DAVE_TOKEN);
    let listed = checked(&dave.get("user/repository_invitations").await, 200);
    let accepted = dave
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", invitation["id"]),
        )
        .await;
    let permission = checked(
        &alice
            .get(&format!(
                "repos/alice/public/collaborators/{DAVE}/permission"
            ))
            .await,
        200,
    );

    // Then the invitation shows write, the one role of a personal repository's collaborator,
    // and dave becomes a writer
    assert_eq!(updated["permissions"], "write");
    assert_eq!(listed[0]["permissions"], "write");
    checked(&accepted, 204);
    assert_eq!(permission["role_name"], "write");
}

#[tokio::test]
async fn populated_lists_page_with_links() {
    // Given two invitations and two deploy keys on acme/public
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let mut invited = Vec::new();
    for login in [fixture::CAROL, DAVE] {
        let path = format!("{PUBLIC}/collaborators/{login}");
        invited.push(checked(&put(&alice, &path, &json!({})).await, 201)["id"].clone());
    }
    let mut keys = Vec::new();
    for key in [KEY_ONE, KEY_TWO] {
        let added = alice
            .post(&format!("{PUBLIC}/keys"), &json!({"key": key}))
            .await;
        keys.push(checked(&added, 201)["id"].clone());
    }

    // When alice reads page 2 of each list, one per page
    let invitations = alice
        .get(&format!("{PUBLIC}/invitations?per_page=1&page=2"))
        .await;
    let key_page = alice.get(&format!("{PUBLIC}/keys?per_page=1&page=2")).await;

    // Then each page holds the second row, and its Link names the first page as prev and first
    for (answer, rows) in [(&invitations, &invited), (&key_page, &keys)] {
        let page = checked(answer, 200);
        assert_eq!(page.as_array().map(Vec::len), Some(1));
        assert_eq!(page[0]["id"], rows[1]);
        let link = answer.header("link");
        assert!(link.contains("page=1>; rel=\"prev\""), "{link}");
        assert!(link.contains("page=1>; rel=\"first\""), "{link}");
    }
}

#[tokio::test]
async fn an_sso_enforced_organization_guards_its_members_invitations_not_outside_ones() {
    // Given invitations to a private repository of the SSO-enforced acme-sso for carol, a member
    // of acme-sso without an SSO session, and for dave, an outside collaborator, and alice, its
    // owner, who has an SSO session
    let server = start(vec![
        json!({"kind": "org_membership", "org": fixture::SSO_ORG, "login": fixture::CAROL}),
        json!({"kind": "repository", "owner": fixture::SSO_ORG, "name": "secured",
               "visibility": "private", "files": {"README.md": "# secured\n"}}),
        json!({"kind": "repository_invitation", "repository": "acme-sso/secured",
               "invitee": fixture::CAROL, "inviter": fixture::ALICE}),
        json!({"kind": "repository_invitation", "repository": "acme-sso/secured",
               "invitee": DAVE, "inviter": fixture::ALICE}),
    ])
    .await;
    sso(&server, fixture::ALICE_ID);
    let held = checked(
        &user(&server, fixture::ALICE_TOKEN)
            .get("repos/acme-sso/secured/invitations")
            .await,
        200,
    );
    let id_of = |login: &str| {
        held.as_array()
            .and_then(|l| l.iter().find(|i| i["invitee"]["login"] == login))
            .map_or_default(|i| i["id"].clone())
    };
    let carol = user(&server, fixture::CAROL_TOKEN);
    let dave = user(&server, DAVE_TOKEN);
    let carols = format!("user/repository_invitations/{}", id_of(fixture::CAROL));
    let daves = format!("user/repository_invitations/{}", id_of(DAVE));

    // When carol lists her invitations, accepts and declines hers, then gets an SSO session and
    // lists again, and dave lists and accepts his without one
    let hidden = carol.get("user/repository_invitations").await;
    let accepted = carol.call(Method::PATCH, &carols).await;
    let declined = carol.call(Method::DELETE, &carols).await;
    sso(&server, fixture::CAROL_ID);
    let shown = checked(&carol.get("user/repository_invitations").await, 200);
    let outside = checked(&dave.get("user/repository_invitations").await, 200);
    let outside_accepted = dave.call(Method::PATCH, &daves).await;

    // Then carol's list leaves the organization out and names it in X-GitHub-SSO, as GitHub
    // answers a list across organizations, both of her writes answer GitHub's SSO 403, and after
    // SSO her invitation is still there; dave, an outside collaborator, needs no SSO
    assert_eq!(ids(&checked(&hidden, 200)), Vec::<i64>::new());
    assert_eq!(
        hidden.header("x-github-sso"),
        format!("partial-results; organizations={}", fixture::SSO_ORG_ID)
    );
    for answer in [&accepted, &declined] {
        assert_eq!(answer.status.as_u16(), 403);
        assert!(
            answer.header("x-github-sso").starts_with("required"),
            "{}",
            answer.header("x-github-sso")
        );
    }
    assert_eq!(
        ids(&shown),
        vec![id_of(fixture::CAROL).as_i64().unwrap_or_default()]
    );
    assert_eq!(
        ids(&outside),
        vec![id_of(DAVE).as_i64().unwrap_or_default()]
    );
    checked(&outside_accepted, 204);
}

#[tokio::test]
async fn an_add_without_a_permission_keeps_the_role_of_a_pending_invitation() {
    // Given carol's admin invitation to acme/public
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let path = format!("{PUBLIC}/collaborators/carol");
    let first = checked(
        &put(&alice, &path, &json!({"permission": "admin"})).await,
        201,
    );

    // When alice adds carol again without a permission, and then with triage
    let again = checked(&put(&alice, &path, &json!({})).await, 201);
    let changed = checked(
        &put(&alice, &path, &json!({"permission": "triage"})).await,
        201,
    );

    // Then the add without a permission keeps admin, as it keeps a collaborator's role, and
    // the one with triage changes the same invitation
    assert_eq!(again["id"], first["id"]);
    assert_eq!(again["permissions"], "admin");
    assert_eq!(changed["id"], first["id"]);
    assert_eq!(changed["permissions"], "triage");
}

#[tokio::test]
async fn an_invitee_who_came_to_own_the_repository_does_not_become_its_collaborator() {
    // Given dave's invitation to acme/public, after which the repository moves to dave
    let server = start(vec![]).await;
    let invitation = checked(
        &put(
            &user(&server, fixture::ALICE_TOKEN),
            &format!("{PUBLIC}/collaborators/{DAVE}"),
            &json!({}),
        )
        .await,
        201,
    );
    let moved = server
        .admin(
            Method::PATCH,
            "repos/acme/public",
            Some(&json!({"owner": DAVE})),
        )
        .await;
    assert!(
        moved.status.is_success(),
        "{}",
        String::from_utf8_lossy(&moved.body)
    );
    let quiet = deliveries(&server, "member").await;

    // When dave accepts the invitation
    let dave = user(&server, DAVE_TOKEN);
    let accepted = dave
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", invitation["id"]),
        )
        .await;
    let left = checked(&dave.get("user/repository_invitations").await, 200);
    let sent = deliveries(&server, "member").await;

    // Then the invitation is used up, and the owner gets no collaborator role and no member event
    checked(&accepted, 204);
    assert_eq!(ids(&left), Vec::<i64>::new());
    assert_eq!(quiet.len() + sent.len(), 0, "{sent:?}");
}

#[tokio::test]
async fn removing_a_collaborator_also_withdraws_their_own_pending_invitation() {
    // Given carol's admin invitation to acme/public, after which the admin API makes her a reader
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let invitation = checked(
        &put(
            &alice,
            &format!("{PUBLIC}/collaborators/carol"),
            &json!({"permission": "admin"}),
        )
        .await,
        201,
    );
    checked(
        &server
            .admin(
                Method::PUT,
                "repository/acme/public/collaborators/carol",
                Some(&json!({"permission": "read"})),
            )
            .await,
        204,
    );

    // When alice removes carol, and carol accepts the older invitation
    let removed = alice
        .call(Method::DELETE, &format!("{PUBLIC}/collaborators/carol"))
        .await;
    let accepted = user(&server, fixture::CAROL_TOKEN)
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", invitation["id"]),
        )
        .await;

    // Then the removal took the invitation with it, and carol has no role
    checked(&removed, 204);
    checked(&accepted, 404);
    assert_eq!(role(&server, fixture::CAROL).await, "");
}

#[tokio::test]
async fn a_body_that_is_not_an_object_is_refused_without_a_change() {
    // Given carol's write invitation to acme/public, and bob, a member of acme without a role
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let invitation = checked(
        &put(&alice, &format!("{PUBLIC}/collaborators/carol"), &json!({})).await,
        201,
    );

    // When alice sends each write a JSON array, which the pinned request schemas do not allow
    let added = put(
        &alice,
        &format!("{PUBLIC}/collaborators/bob"),
        &json!(["admin"]),
    )
    .await;
    let updated = alice
        .call_json(
            Method::PATCH,
            &format!("{PUBLIC}/invitations/{}", invitation["id"]),
            &json!(["admin"]),
        )
        .await;
    let created = alice
        .post(&format!("{PUBLIC}/keys"), &json!([KEY_ONE, "CI", false]))
        .await;
    let null_permission = put(
        &alice,
        &format!("{PUBLIC}/collaborators/{DAVE}"),
        &json!({"permission": null}),
    )
    .await;
    let null_permissions = alice
        .call_json(
            Method::PATCH,
            &format!("{PUBLIC}/invitations/{}", invitation["id"]),
            &json!({"permissions": null}),
        )
        .await;
    let null_title = alice
        .post(
            &format!("{PUBLIC}/keys"),
            &json!({"key": KEY_ONE, "title": null}),
        )
        .await;

    // Then each is refused, as are a null permission, permissions and title, which the
    // schemas give only as strings; bob has no role, the invitation keeps its role, dave gets
    // no invitation, and no key is added
    for answer in [
        &added,
        &updated,
        &created,
        &null_permission,
        &null_permissions,
        &null_title,
    ] {
        checked(answer, 422);
    }
    assert_eq!(role(&server, fixture::BOB).await, "");
    let listed = checked(&alice.get(&format!("{PUBLIC}/invitations")).await, 200);
    assert_eq!(ids(&listed), ids(&json!([invitation])));
    assert_eq!(listed[0]["permissions"], "write");
    let keys = checked(&alice.get(&format!("{PUBLIC}/keys")).await, 200);
    assert_eq!(ids(&keys), Vec::<i64>::new());
}

#[tokio::test]
async fn a_member_of_a_team_with_access_to_a_fork_is_added_without_an_invitation() {
    // Given alice's private fork of acme/private, and an acme team that holds carol and has
    // write access to the fork
    let server = start(vec![
        json!({"kind": "org_membership", "org": fixture::ORG, "login": fixture::CAROL}),
        json!({"kind": "repository", "owner": fixture::ALICE, "name": "fork",
               "visibility": "private", "fork_of": "acme/private"}),
        json!({"kind": "team", "org": fixture::ORG, "name": "Fork Writers",
               "members": [{"login": fixture::CAROL}],
               "repositories": [{"repository": "alice/fork", "permission": "write"}]}),
    ])
    .await;
    let alice = user(&server, fixture::ALICE_TOKEN);

    // When alice adds carol to the fork
    let added = put(&alice, "repos/alice/fork/collaborators/carol", &json!({})).await;
    let invitations = checked(&alice.get("repos/alice/fork/invitations").await, 200);

    // Then carol, whose team is already a collaborator, is added at once with 204, as the
    // description lists for an existing team member, and has no invitation
    checked(&added, 204);
    assert_eq!(ids(&invitations), Vec::<i64>::new());
}

#[tokio::test]
async fn the_users_invitation_list_names_its_scopes_and_answers_a_matching_etag_with_304() {
    // Given carol with a classic token
    let server = start(vec![]).await;
    let carol = user(&server, fixture::CAROL_TOKEN);

    // When carol lists her invitations, then lists them again with the answer's ETag
    let listed = carol.get("user/repository_invitations").await;
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::IF_NONE_MATCH,
        http::HeaderValue::from_str(listed.header("etag"))
            .unwrap_or_else(|e| panic!("an ETag header value: {e}")),
    );
    let again = carol
        .call_headers(Method::GET, "user/repository_invitations", headers)
        .await;

    // Then the answer names the scopes live GitHub names for it, and the repeat is a 304, as
    // live GitHub answered the same list with its ETag (2026-12-02)
    checked(&listed, 200);
    assert_eq!(
        listed.header("x-accepted-oauth-scopes"),
        "public_repo, repo, repo:invite"
    );
    assert_eq!(again.status.as_u16(), 304);
}

#[tokio::test]
async fn a_deploy_key_goes_with_the_personal_token_that_created_it() {
    // Given a key alice adds to acme/public with her personal token, and a second token of hers
    let server = start(vec![json!({"kind": "token", "user": fixture::ALICE,
                                   "token": "ghp_alice_second_token", "scopes": ["repo"]})])
    .await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let key = checked(
        &alice
            .post(&format!("{PUBLIC}/keys"), &json!({"key": KEY_ONE}))
            .await,
        201,
    );

    // When the token that created it is revoked, and alice reads and adds keys with the other
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let token = tx
                .table::<Tokens>()
                .iter()
                .find(|t| t.token == fixture::ALICE_TOKEN)
                .cloned()
                .ok_or_else(hubdouble_model::ApiError::not_found)?;
            let mut revoked = (*token).clone();
            revoked.revoked = true;
            tx.table_mut::<Tokens>().replace(revoked)?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("revoke the token: {e}"));
    let second = user(&server, "ghp_alice_second_token");
    let read = second.get(&format!("{PUBLIC}/keys/{}", key["id"])).await;
    let listed = checked(&second.get(&format!("{PUBLIC}/keys")).await, 200);
    let again = second
        .post(&format!("{NOTES}/keys"), &json!({"key": KEY_ONE}))
        .await;

    // Then the key is gone with the token, as GitHub deletes a deploy key with the personal
    // access token that created it, and its key can be added again
    checked(&read, 404);
    assert_eq!(ids(&listed), Vec::<i64>::new());
    checked(&again, 201);
}

#[tokio::test]
async fn a_fork_of_an_internal_repository_takes_no_outside_collaborator() {
    // Given alice's private fork of the internal acme/root, and an invitation of dave to it
    // that the seed made
    let server = start(vec![
        json!({"kind": "repository", "owner": fixture::ORG, "name": "root",
               "visibility": "internal", "files": {"README.md": "# root\n"}}),
        json!({"kind": "repository", "owner": fixture::ALICE, "name": "fork",
               "visibility": "private", "fork_of": "acme/root"}),
        json!({"kind": "repository_invitation", "repository": "alice/fork",
               "invitee": DAVE}),
    ])
    .await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let dave = user(&server, DAVE_TOKEN);
    let seeded = checked(&dave.get("user/repository_invitations").await, 200);

    // When alice adds dave, who has no access to acme/root, and bob, a member of acme who reads
    // it, and dave accepts the seeded invitation
    let outside = put(&alice, "repos/alice/fork/collaborators/dave", &json!({})).await;
    let member = put(&alice, "repos/alice/fork/collaborators/bob", &json!({})).await;
    let accepted = dave
        .call(
            Method::PATCH,
            &format!("user/repository_invitations/{}", seeded[0]["id"]),
        )
        .await;

    // Then dave is refused both ways, as GitHub says outside collaborators "can no longer be
    // added to forks unless they're added to the root" of an internal repository, and bob is
    // invited
    let refused = checked(&outside, 422);
    assert_eq!(refused["errors"][0]["resource"], "Repository");
    assert_eq!(refused["errors"][0]["code"], "custom");
    checked(&member, 201);
    checked(&accepted, 422);
}

#[tokio::test]
async fn a_direct_add_without_a_permission_keeps_the_role_of_a_pending_invitation() {
    // Given carol's triage invitation to acme/public, after which carol joins acme
    let server = start(vec![]).await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let path = format!("{PUBLIC}/collaborators/carol");
    checked(
        &put(&alice, &path, &json!({"permission": "triage"})).await,
        201,
    );
    checked(
        &server
            .admin(
                Method::POST,
                "org_membership",
                Some(&json!({"org": fixture::ORG, "login": fixture::CAROL})),
            )
            .await,
        201,
    );

    // When alice adds carol, now a member, without a permission
    let added = put(&alice, &path, &json!({})).await;

    // Then carol is added at once with the invitation's triage role, as an add without a
    // permission keeps the role of a pending invitation
    checked(&added, 204);
    assert_eq!(role(&server, fixture::CAROL).await, "triage");
}

#[tokio::test]
async fn a_direct_add_ignores_an_expired_invitation_and_takes_a_member_of_a_forks_organization() {
    // Given carol's admin invitation to acme/public from 2020, which has expired, after which
    // carol joins acme; and acme-sso's internal fork of the internal acme/root, with dave a member
    // of acme-sso
    let server = start(vec![
        json!({"kind": "repository_invitation", "repository": "acme/public",
               "invitee": fixture::CAROL, "inviter": fixture::ALICE, "permission": "admin",
               "created_at": "2020-01-01T00:00:00Z"}),
        json!({"kind": "org_membership", "org": fixture::ORG, "login": fixture::CAROL}),
        json!({"kind": "org_membership", "org": fixture::SSO_ORG, "login": DAVE}),
        json!({"kind": "repository", "owner": fixture::ORG, "name": "root",
               "visibility": "internal", "files": {"README.md": "# root\n"}}),
        json!({"kind": "repository", "owner": fixture::SSO_ORG, "name": "fork",
               "visibility": "internal", "fork_of": "acme/root"}),
    ])
    .await;
    sso(&server, fixture::ALICE_ID);
    let alice = user(&server, fixture::ALICE_TOKEN);

    // When alice adds carol to acme/public without a permission, and dave to acme-sso/fork
    let carol = put(&alice, &format!("{PUBLIC}/collaborators/carol"), &json!({})).await;
    let dave = put(&alice, "repos/acme-sso/fork/collaborators/dave", &json!({})).await;

    // Then carol gets the add's write default, not the expired invitation's admin, and dave, a
    // member of the fork's organization and so not an outside collaborator, is added at once
    checked(&carol, 204);
    assert_eq!(role(&server, fixture::CAROL).await, "write");
    checked(&dave, 204);
}

#[tokio::test]
async fn removing_a_collaborator_deletes_their_forks_of_the_private_repository() {
    // Given dave and bob, direct writers of acme/private, bob also a member of acme, each with a
    // private fork of it, and dave with a public one; alice's private forks of acme/private and
    // of dave's fork; dave's private fork of acme-sso's fork of acme/private; and carol, a direct
    // writer of alice's fork who also writes to it through an acme team, with her private fork
    // of it
    let server = start(vec![
        json!({"kind": "repository", "owner": DAVE, "name": "private",
               "visibility": "private", "fork_of": "acme/private"}),
        json!({"kind": "repository", "owner": DAVE, "name": "copy",
               "visibility": "public", "fork_of": "acme/private"}),
        json!({"kind": "repository", "owner": fixture::SSO_ORG, "name": "private",
               "visibility": "private", "fork_of": "acme/private"}),
        json!({"kind": "repository", "owner": DAVE, "name": "sso",
               "visibility": "private", "fork_of": "acme-sso/private"}),
        json!({"kind": "repository", "owner": fixture::BOB, "name": "private",
               "visibility": "private", "fork_of": "acme/private"}),
        json!({"kind": "repository", "owner": fixture::ALICE, "name": "fork",
               "visibility": "private", "fork_of": "acme/private"}),
        json!({"kind": "repository", "owner": fixture::ALICE, "name": "nested",
               "visibility": "private", "fork_of": "dave/private"}),
        json!({"kind": "repository", "owner": fixture::CAROL, "name": "fork",
               "visibility": "private", "fork_of": "alice/fork"}),
        json!({"kind": "org_membership", "org": fixture::ORG, "login": fixture::CAROL}),
        json!({"kind": "team", "org": fixture::ORG, "name": "Fork Writers",
               "members": [{"login": fixture::CAROL}],
               "repositories": [{"repository": "alice/fork", "permission": "write"}]}),
    ])
    .await;
    for path in [
        "acme/private/collaborators/dave",
        "acme/private/collaborators/bob",
        "alice/fork/collaborators/carol",
    ] {
        checked(
            &server
                .admin(
                    Method::PUT,
                    &format!("repository/{path}"),
                    Some(&json!({"permission": "write"})),
                )
                .await,
            204,
        );
    }
    let alice = user(&server, fixture::ALICE_TOKEN);
    let dave = user(&server, DAVE_TOKEN);
    let bob = user(&server, fixture::BOB_TOKEN);
    let carol = user(&server, fixture::CAROL_TOKEN);
    checked(&dave.get("repos/dave/private").await, 200);

    // When alice removes dave and bob from acme/private, and carol from her fork
    let removed = alice
        .call(Method::DELETE, "repos/acme/private/collaborators/dave")
        .await;
    let left = alice
        .call(Method::DELETE, "repos/acme/private/collaborators/bob")
        .await;
    let dropped = alice
        .call(Method::DELETE, "repos/alice/fork/collaborators/carol")
        .await;

    // Then dave's fork is gone, as GitHub deletes "any of their forks of that private
    // repository" when it removes a person's access, while his fork below acme-sso's fork stays,
    // as "Forks created in another organization will not be deleted when individual access is
    // removed from the upstream repository"; alice's forks stay, her fork of dave's fork now a
    // fork of acme/private; dave's public fork, a state only a seed makes, as GitHub's "private
    // repository forks are private", stays as the store keeps a public fork of a deleted private
    // repository; bob, a member, keeps his fork, as "A user can still have access to the
    // repository through organization permissions like base repository permissions"; and
    // carol, who keeps access through her team, keeps hers, as GitHub deletes forks only for
    // team members who "do not have access to the repository through another team"
    checked(&removed, 204);
    checked(&left, 204);
    checked(&dropped, 204);
    checked(&dave.get("repos/dave/private").await, 404);
    checked(&dave.get("repos/dave/copy").await, 200);
    checked(&carol.get("repos/carol/fork").await, 200);
    checked(&dave.get("repos/dave/sso").await, 200);
    let nested = checked(&alice.get("repos/alice/nested").await, 200);
    assert_eq!(nested["parent"]["full_name"], "acme/private");
    checked(&alice.get("repos/alice/fork").await, 200);
    checked(&bob.get("repos/bob/private").await, 200);
}

#[tokio::test]
async fn a_fork_far_below_an_internal_root_takes_no_outside_collaborator() {
    // Given a chain of 70 private forks of alice below the internal acme/root
    let mut extra = vec![
        json!({"kind": "repository", "owner": fixture::ORG, "name": "root",
                                "visibility": "internal", "files": {"README.md": "# root\n"}}),
    ];
    let mut parent = "acme/root".to_owned();
    for depth in 1..=70 {
        let name = format!("fork{depth}");
        extra.push(
            json!({"kind": "repository", "owner": fixture::ALICE, "name": name,
                          "visibility": "private", "fork_of": parent}),
        );
        parent = format!("{}/{name}", fixture::ALICE);
    }
    let server = start(extra).await;
    let alice = user(&server, fixture::ALICE_TOKEN);

    // When alice adds dave, who has no access to acme/root, to the deepest fork
    let added = put(
        &alice,
        &format!("repos/{parent}/collaborators/dave"),
        &json!({}),
    )
    .await;

    // Then dave is refused, as outside collaborators "can no longer be added to forks unless
    // they're added to the root" of an internal repository
    let refused = checked(&added, 422);
    assert_eq!(refused["errors"][0]["resource"], "Repository");
}

#[tokio::test]
async fn an_outside_collaborator_works_on_a_private_repository_of_an_sso_organization_without_sso()
{
    // Given dave's invitation to a private repository of the SSO-enforced acme-sso, and carol,
    // an outside collaborator with admin on another, neither with an SSO session
    let server = start(vec![
        json!({"kind": "repository", "owner": fixture::SSO_ORG, "name": "secured",
               "visibility": "private", "files": {"README.md": "# secured\n"}}),
        json!({"kind": "repository_invitation", "repository": "acme-sso/secured",
               "invitee": DAVE, "inviter": fixture::ALICE}),
        json!({"kind": "repository", "owner": fixture::SSO_ORG, "name": "vault",
               "visibility": "private", "files": {"README.md": "# vault\n"},
               "collaborators": [{"login": fixture::CAROL, "permission": "admin"}]}),
    ])
    .await;
    let dave = user(&server, DAVE_TOKEN);
    let carol = user(&server, fixture::CAROL_TOKEN);
    let invitations = checked(&dave.get("user/repository_invitations").await, 200);
    let id = invitations[0]["id"].clone();

    // When dave accepts and reads the repository, and carol reads hers, replaces its topics
    // and edits its description
    let accepted = dave
        .call(Method::PATCH, &format!("user/repository_invitations/{id}"))
        .await;
    let read = dave.get("repos/acme-sso/secured").await;
    let carols = carol.get("repos/acme-sso/vault").await;
    let topics = put(
        &carol,
        "repos/acme-sso/vault/topics",
        &json!({"names": ["kept"]}),
    )
    .await;
    let edited = carol
        .call_json(
            Method::PATCH,
            "repos/acme-sso/vault",
            &json!({"description": "outside"}),
        )
        .await;

    // Then each passes, as GitHub's SSO docs say "SSO authentication is not required for
    // outside collaborators"
    checked(&accepted, 204);
    checked(&read, 200);
    checked(&carols, 200);
    assert_eq!(checked(&topics, 200)["names"], json!(["kept"]));
    assert_eq!(checked(&edited, 200)["description"], "outside");
}

#[tokio::test]
async fn an_outside_collaborator_with_a_pending_invitation_to_the_organization_needs_no_sso() {
    // Given carol, an admin collaborator on a private repository of the SSO-enforced acme-sso
    // whose invitation to acme-sso waits, without an SSO session
    let server = start(vec![
        json!({"kind": "repository", "owner": fixture::SSO_ORG, "name": "vault",
               "visibility": "private", "files": {"README.md": "# vault\n"},
               "collaborators": [{"login": fixture::CAROL, "permission": "admin"}]}),
        json!({"kind": "org_membership", "org": fixture::SSO_ORG, "login": fixture::CAROL,
               "state": "pending"}),
    ])
    .await;
    let carol = user(&server, fixture::CAROL_TOKEN);

    // When she reads the repository and replaces its topics
    let read = carol.get("repos/acme-sso/vault").await;
    let topics = put(
        &carol,
        "repos/acme-sso/vault/topics",
        &json!({"names": ["kept"]}),
    )
    .await;

    // Then both pass, as a pending invitee is still an outside collaborator, whom GitHub's
    // SSO docs exempt
    checked(&read, 200);
    checked(&topics, 200);
}

#[tokio::test]
async fn a_public_repository_of_an_sso_organization_takes_no_administration_without_sso() {
    // Given a public repository of acme-sso with a deploy key and an invitation of dave, alice,
    // an owner of acme-sso whose token has no SSO for it, and carol, an outside collaborator
    // with admin on it
    let server = start(vec![
        json!({"kind": "repository", "owner": fixture::SSO_ORG, "name": "open",
               "visibility": "public", "files": {"README.md": "# open\n"},
               "collaborators": [{"login": fixture::CAROL, "permission": "admin"}]}),
        json!({"kind": "deploy_key", "repository": "acme-sso/open", "key": KEY_ONE,
               "added_by": fixture::ALICE}),
        json!({"kind": "repository_invitation", "repository": "acme-sso/open",
               "invitee": DAVE, "inviter": fixture::ALICE}),
    ])
    .await;
    let alice = user(&server, fixture::ALICE_TOKEN);
    let base = "repos/acme-sso/open";

    // When alice administers its collaborators, invitations and deploy keys, and reads it
    let answers = [
        put(&alice, &format!("{base}/collaborators/dave"), &json!({})).await,
        alice
            .call(Method::DELETE, &format!("{base}/collaborators/dave"))
            .await,
        alice.get(&format!("{base}/invitations")).await,
        alice.get(&format!("{base}/keys")).await,
        alice
            .post(&format!("{base}/keys"), &json!({"key": KEY_TWO}))
            .await,
    ];
    let read = alice.get(base).await;
    let carol = user(&server, fixture::CAROL_TOKEN);
    let outside_keys = carol.get(&format!("{base}/keys")).await;
    let outside_invitations = carol.get(&format!("{base}/invitations")).await;

    // Then each of alice's administration calls answers GitHub's SSO 403, as an SSO-enforced
    // organization's resources need SSO, while the read of the public repository passes, and
    // carol's calls pass, as "SSO authentication is not required for outside collaborators"
    checked(&outside_keys, 200);
    checked(&outside_invitations, 200);
    for answer in &answers {
        assert_eq!(answer.status.as_u16(), 403, "{:?}", answer.body);
        assert!(
            answer.header("x-github-sso").starts_with("required"),
            "{}",
            answer.header("x-github-sso")
        );
    }
    checked(&read, 200);
}
