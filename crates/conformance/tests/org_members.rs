use std::collections::BTreeMap;

use http::{HeaderMap, HeaderValue, Method, StatusCode};
use hubdouble_api_orgs::OrgSettings;
use hubdouble_model::{Timestamp, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, Builder, GoGithub, TestServer, fixture, validate};
use serde_json::{Value, json};

const OWNER_TOKEN: &str = "ghp_a11ce_with_admin_org_conformance";
const READ_ORG_TOKEN: &str = "ghp_a11ce_with_read_org_conformance";
const GIST_TOKEN: &str = "ghp_a11ce_with_gist_conformance";
const DAVE_TOKEN: &str = "ghp_da7e_org_writer_conformance";
const INSTALLATION_TOKEN: &str = "ghs_member_writer_conformance";
const BOB_APP_TOKEN: &str = "ghu_bob_of_the_fixture_app";
const ALICE_APP_TOKEN: &str = "ghu_a11ce_of_the_fixture_app";
const DOOMED_ORG_ID: i64 = 2101;
const TEAM_ID: i64 = 6001;
const ORG_WRITER: [&str; 3] = ["repo", "read:org", "write:org"];

fn setup() -> Builder {
    setup_with(&[])
}

fn setup_with(app_permissions: &[(&str, &str)]) -> Builder {
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for mut entry in fixture::seed() {
        match entry["kind"].as_str() {
            Some("app") => {
                entry["events"] = json!(["organization", "membership", "member"]);
                entry["permissions"]["members"] = json!("write");
                for (permission, access) in app_permissions {
                    entry["permissions"][permission] = json!(access);
                }
            }
            Some("installation") => {
                entry["repository_selection"] = json!("all");
                if let Some(fields) = entry.as_object_mut() {
                    fields.remove("repositories");
                }
                entry["permissions"]["members"] = json!("write");
                for (permission, access) in app_permissions {
                    entry["permissions"][permission] = json!(access);
                }
            }
            Some("user") if entry["login"] == "alice" => {
                entry["tokens"] = json!([
                    {"token": fixture::ALICE_TOKEN, "scopes": ORG_WRITER},
                    {"token": OWNER_TOKEN, "scopes": ["admin:org"]},
                    {"token": READ_ORG_TOKEN, "scopes": ["read:org"]},
                    {"token": GIST_TOKEN, "scopes": ["gist"]},
                ]);
            }
            Some("user") => {
                let token = entry["tokens"][0]["token"].clone();
                entry["tokens"] = json!([{"token": token, "scopes": ORG_WRITER}]);
            }
            _ => {}
        }
        builder = builder.entry(entry);
    }
    builder.entry(json!({
        "kind": "team", "id": TEAM_ID, "org": "acme", "name": "Crew",
        "members": [{"login": "bob"}],
    }))
}

fn add_token(server: &TestServer, token: &str, kind: TokenKind, user_id: Option<i64>) {
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: token.into(),
                kind,
                user_id,
                app_id: Some(fixture::APP_ID),
                installation_id: user_id.is_none().then_some(fixture::INSTALLATION_ID),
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
        .unwrap_or_else(|error| panic!("{error}"));
}

fn as_user(server: &TestServer, token: &str) -> GoGithub {
    GoGithub::new(server).with_token(token)
}

fn expect(answer: Answer, status: u16) -> Answer {
    assert_eq!(answer.status.as_u16(), status, "{:?}", answer.body);
    answer
}

fn logins(answer: &Answer) -> Vec<String> {
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    answer
        .json()
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {:?}", answer.body))
        .iter()
        .map(|item| item["login"].as_str().unwrap_or_default().to_owned())
        .collect()
}

async fn deliveries(server: &TestServer) -> Vec<(String, Value)> {
    let drained = server.admin(Method::POST, "hooks/drain", None).await;
    assert_eq!(drained.status, StatusCode::NO_CONTENT);
    server
        .receiver
        .received()
        .await
        .iter()
        .map(|delivery| {
            let event = delivery.header("x-github-event").to_owned();
            let payload = delivery.json();
            let action = payload["action"].as_str().unwrap_or_default().to_owned();
            assert!(delivery.signed_with(fixture::WEBHOOK_SECRET));
            validate::webhook_payload(&event, Some(&action), &payload)
                .unwrap_or_else(|errors| panic!("{event}.{action}: {errors:?}"));
            (format!("{event}.{action}"), payload)
        })
        .collect()
}

#[tokio::test]
async fn an_owner_invites_a_user_who_accepts_and_an_owner_removes() {
    // Given acme, its owner alice, and carol outside it with a direct grant on acme/private
    let server = setup().start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    let membership = "orgs/acme/memberships/carol";
    expect(carol.get("repos/acme/private").await, 200);

    // When alice sets carol's membership
    let invited = expect(
        alice
            .call_json(Method::PUT, membership, &json!({"role": "member"}))
            .await,
        200,
    )
    .json();

    // Then carol is invited, and sees the invitation among her memberships
    assert_eq!(invited["state"], "pending");
    assert_eq!(invited["role"], "member");
    assert_eq!(invited["user"]["id"], fixture::CAROL_ID);
    assert_eq!(invited["organization"]["id"], fixture::ORG_ID);
    assert_eq!(invited["direct_membership"], true);
    assert_eq!(
        invited["enterprise_teams_providing_indirect_membership"],
        json!([])
    );
    let pending = expect(carol.get("user/memberships/orgs?state=pending").await, 200).json();
    assert_eq!(pending.as_array().map(Vec::len), Some(1));
    assert_eq!(pending[0]["organization"]["login"], "acme");
    let active = expect(carol.get("user/memberships/orgs?state=active").await, 200).json();
    assert_eq!(active, json!([]));
    expect(alice.get("orgs/acme/members/carol").await, 404);

    // When carol accepts
    let accepted = expect(
        carol
            .call_json(
                Method::PATCH,
                "user/memberships/orgs/acme",
                &json!({"state": "active"}),
            )
            .await,
        200,
    )
    .json();

    // Then she is an active member
    assert_eq!(accepted["state"], "active");
    let own = expect(carol.get("user/memberships/orgs/acme").await, 200).json();
    assert_eq!(own["state"], "active");
    expect(alice.get("orgs/acme/members/carol").await, 204);

    // When alice makes her an owner, and then removes her
    let promoted = expect(
        alice
            .call_json(Method::PUT, membership, &json!({"role": "admin"}))
            .await,
        200,
    )
    .json();
    assert_eq!(promoted["role"], "admin");
    assert_eq!(promoted["state"], "active");
    expect(
        alice.call(Method::DELETE, "orgs/acme/members/carol").await,
        204,
    );

    // Then the membership is gone, and each change of state sent one signed delivery by its actor
    expect(alice.get(membership).await, 404);
    expect(carol.get("user/memberships/orgs/acme").await, 404);
    expect(carol.get("repos/acme/private").await, 404);
    let sent = deliveries(&server).await;
    let names: Vec<&str> = sent.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "organization.member_invited",
            "organization.member_added",
            "organization.member_removed",
            "member.removed"
        ]
    );
    assert_eq!(sent[3].1["member"]["id"], fixture::CAROL_ID);
    assert_eq!(sent[3].1["repository"]["id"], fixture::PRIVATE_REPO_ID);
    assert_eq!(sent[0].1["invitation"]["login"], "carol");
    assert_eq!(sent[0].1["invitation"]["inviter"]["id"], fixture::ALICE_ID);
    assert_eq!(sent[0].1["sender"]["id"], fixture::ALICE_ID);
    assert_eq!(sent[1].1["membership"]["user"]["id"], fixture::CAROL_ID);
    assert_eq!(sent[1].1["sender"]["id"], fixture::CAROL_ID);
    assert_eq!(sent[2].1["membership"]["user"]["id"], fixture::CAROL_ID);
    assert_eq!(sent[2].1["membership"]["role"], "admin");
    assert_eq!(sent[2].1["sender"]["id"], fixture::ALICE_ID);
}

#[tokio::test]
async fn an_installation_that_removes_a_membership_takes_the_member_out_of_teams() {
    // Given bob, a member of acme and of its team crew, and an installation that writes members
    let server = setup()
        .entry(json!({
            "kind": "org_membership", "org": "acme", "login": "bob", "public": true,
        }))
        .start()
        .await;
    add_token(&server, INSTALLATION_TOKEN, TokenKind::Installation, None);
    let installation = as_user(&server, INSTALLATION_TOKEN);
    let team_membership = "orgs/acme/teams/crew/memberships/bob";
    expect(installation.get(team_membership).await, 200);
    assert_eq!(
        logins(&installation.get("orgs/acme/public_members").await),
        ["bob"]
    );

    // When the installation removes bob's membership
    expect(
        installation
            .call(Method::DELETE, "orgs/acme/memberships/bob")
            .await,
        204,
    );

    // Then bob is out of the org and the team, and the App's bot is the sender of both events
    expect(installation.get("orgs/acme/members/bob").await, 404);
    expect(installation.get(team_membership).await, 404);
    assert_eq!(
        logins(&installation.get("orgs/acme/public_members").await),
        Vec::<String>::new()
    );
    let sent = deliveries(&server).await;
    let names: Vec<&str> = sent.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["organization.member_removed", "membership.removed"]);
    assert_eq!(sent[0].1["membership"]["user"]["id"], fixture::BOB_ID);
    assert_eq!(sent[0].1["sender"]["type"], "Bot");
    assert_eq!(sent[1].1["member"]["id"], fixture::BOB_ID);
    assert_eq!(sent[1].1["team"]["id"], TEAM_ID);
}

#[tokio::test]
async fn only_the_membership_route_cancels_an_invitation() {
    // Given carol, invited to acme
    let server = setup().start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let membership = "orgs/acme/memberships/carol";
    expect(
        alice.call_json(Method::PUT, membership, &json!({})).await,
        200,
    );

    // When alice removes her as a member, then removes her membership
    let as_member = alice.call(Method::DELETE, "orgs/acme/members/carol").await;
    let pending = expect(alice.get(membership).await, 200).json();
    let cancelled = alice.call(Method::DELETE, membership).await;

    // Then only the second finds her, and no member left the org
    assert_eq!(as_member.status, StatusCode::NOT_FOUND);
    assert_eq!(pending["state"], "pending");
    assert_eq!(cancelled.status, StatusCode::NO_CONTENT);
    expect(alice.get(membership).await, 404);
    let sent = deliveries(&server).await;
    let names: Vec<&str> = sent.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["organization.member_invited"]);
}

#[tokio::test]
async fn member_lists_show_a_concealed_member_only_to_members() {
    // Given acme with alice, an owner and public member, and bob, a concealed member
    let server = setup()
        .entry(json!({
            "kind": "org_membership", "org": "acme", "login": "alice", "public": true,
        }))
        .start()
        .await;
    let anonymous = GoGithub::new(&server);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);

    // When the members are listed by a member and by callers outside the org
    let seen_by_bob = logins(&bob.get("orgs/acme/members").await);
    let seen_by_carol = logins(&carol.get("orgs/acme/members").await);
    let seen_by_anyone = logins(&anonymous.get("orgs/acme/members").await);

    // Then only the member sees bob, and the public list holds alice for everyone
    assert_eq!(seen_by_bob, ["alice", "bob"]);
    assert_eq!(seen_by_carol, ["alice"]);
    assert_eq!(seen_by_anyone, ["alice"]);
    assert_eq!(
        logins(&anonymous.get("orgs/acme/public_members").await),
        ["alice"]
    );
    assert_eq!(
        logins(&bob.get("orgs/acme/public_members").await),
        ["alice"]
    );

    // And the role filter narrows the list, while an unknown role lists everyone, as live
    // `GET /orgs/cli/members?role=bogus` does
    assert_eq!(
        logins(&bob.get("orgs/acme/members?role=admin").await),
        ["alice"]
    );
    assert_eq!(
        logins(&bob.get("orgs/acme/members?role=member").await),
        ["bob"]
    );
    assert_eq!(
        logins(&bob.get("orgs/acme/members?role=bogus").await),
        ["alice", "bob"]
    );

    // And a caller outside the organization cannot tell the roles of public members apart, as
    // live `GET /orgs/cli/members` lists the same users for `role=admin` and `role=member`
    for role in ["admin", "member"] {
        let path = format!("orgs/acme/members?role={role}");
        assert_eq!(logins(&anonymous.get(&path).await), ["alice"]);
        assert_eq!(logins(&carol.get(&path).await), ["alice"]);
    }

    // And a page links to the next one by the organization's ID
    let first = bob.get("orgs/acme/members?per_page=1").await;
    assert_eq!(logins(&first), ["alice"]);
    let next = format!(
        "<{}organizations/{}/members?per_page=1&page=2>; rel=\"next\"",
        bob.base(),
        fixture::ORG_ID
    );
    assert!(
        first.header("link").contains(&next),
        "{}",
        first.header("link")
    );
}

#[tokio::test]
async fn the_two_factor_filters_are_for_owners() {
    // Given acme's owner alice, its member bob, and an anonymous caller
    let server = setup().start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let anonymous = GoGithub::new(&server);

    let disabled = expect(bob.get("user").await, 200).json();
    assert_eq!(disabled["two_factor_authentication"], false);
    for (filter, listed) in [
        ("2fa_disabled", vec!["alice", "bob"]),
        ("2fa_insecure", Vec::new()),
    ] {
        // When each lists the members with a two-factor filter
        let path = format!("orgs/acme/members?filter={filter}");
        let for_owner = alice.get(&path).await;
        let for_member = bob.get(&path).await;
        let for_anyone = anonymous.get(&path).await;

        // Then the owner gets the members that the user read reports without two-factor
        // authentication, none of them with an insecure method, and the others GitHub's 422
        assert_eq!(logins(&for_owner), listed);
        assert_eq!(for_member.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(for_anyone.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            for_anyone.json()["documentation_url"],
            "https://docs.github.com/v3/orgs/members/#audit-two-factor-auth"
        );
    }
    assert_eq!(
        logins(&bob.get("orgs/acme/members?filter=all").await),
        ["alice", "bob"]
    );
}

#[tokio::test]
async fn a_member_publicizes_and_conceals_only_their_own_membership() {
    // Given bob, a concealed member of acme, and carol outside it
    let server = setup().start().await;
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    let anonymous = GoGithub::new(&server);
    assert_eq!(
        logins(&anonymous.get("users/bob/orgs").await),
        Vec::<String>::new()
    );

    // When bob publicizes his membership
    expect(
        bob.call(Method::PUT, "orgs/acme/public_members/bob").await,
        204,
    );

    // Then everyone sees it
    expect(anonymous.get("orgs/acme/public_members/bob").await, 204);
    assert_eq!(
        logins(&anonymous.get("orgs/acme/public_members").await),
        ["bob"]
    );
    assert_eq!(logins(&anonymous.get("users/bob/orgs").await), ["acme"]);

    // And nobody changes another member's, or publicizes a membership they do not have
    expect(
        bob.call(Method::PUT, "orgs/acme/public_members/alice")
            .await,
        403,
    );
    expect(
        carol
            .call(Method::DELETE, "orgs/acme/public_members/bob")
            .await,
        403,
    );
    expect(
        carol
            .call(Method::PUT, "orgs/acme/public_members/carol")
            .await,
        403,
    );
    expect(anonymous.get("orgs/acme/public_members/bob").await, 204);

    // When bob conceals it again
    expect(
        bob.call(Method::DELETE, "orgs/acme/public_members/bob")
            .await,
        204,
    );

    // Then it is hidden
    expect(anonymous.get("orgs/acme/public_members/bob").await, 404);
    assert_eq!(
        logins(&anonymous.get("users/bob/orgs").await),
        Vec::<String>::new()
    );
    expect(anonymous.get("users/nobody-here/orgs").await, 404);
    assert_eq!(
        logins(&anonymous.get("users/ghost/orgs").await),
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn a_membership_is_read_only_by_members_of_the_org() {
    // Given acme's member bob, and carol outside it
    let server = setup().start().await;
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    let anonymous = GoGithub::new(&server);

    // When each reads a membership
    let seen = bob.get("orgs/acme/memberships/alice").await;
    let absent = bob.get("orgs/acme/memberships/carol").await;
    let outside = carol.get("orgs/acme/memberships/alice").await;
    let signed_out = anonymous.get("orgs/acme/memberships/alice").await;

    // Then the member reads it, the outsider is refused, and an anonymous caller must sign in,
    // as live `GET /orgs/cli/memberships/williammartin` answers
    assert_eq!(seen.status, StatusCode::OK);
    assert_eq!(seen.json()["role"], "admin");
    assert_eq!(seen.json()["state"], "active");
    assert_eq!(absent.status, StatusCode::NOT_FOUND);
    assert_eq!(outside.status, StatusCode::FORBIDDEN);
    assert_eq!(signed_out.status, StatusCode::UNAUTHORIZED);
    expect(anonymous.get("user/memberships/orgs").await, 401);

    // And an unknown state of the caller's own memberships is refused, as live
    // `GET /user/memberships/orgs?state=bogus` is
    expect(bob.get("user/memberships/orgs?state=").await, 200);
    let unknown = bob.get("user/memberships/orgs?state=bogus").await;
    assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        unknown.json()["documentation_url"],
        "https://docs.github.com/v3/orgs/#list-your-organization-memberships"
    );
}

#[tokio::test]
async fn an_org_keeps_its_last_owner_and_takes_member_writes_only_from_owners() {
    // Given acme, whose only owner is alice, and its member bob
    let server = setup().start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);

    // When alice removes or demotes herself, and bob writes memberships
    let removed = alice.call(Method::DELETE, "orgs/acme/members/alice").await;
    let left = alice
        .call(Method::DELETE, "orgs/acme/memberships/alice")
        .await;
    let demoted = alice
        .call_json(
            Method::PUT,
            "orgs/acme/memberships/alice",
            &json!({"role": "member"}),
        )
        .await;
    let by_member = bob.call(Method::DELETE, "orgs/acme/members/alice").await;
    let invited_by_member = bob
        .call_json(Method::PUT, "orgs/acme/memberships/carol", &json!({}))
        .await;

    // Then each is refused and alice is still the owner
    for answer in [removed, left, demoted, by_member, invited_by_member] {
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{:?}", answer.body);
    }
    let kept = expect(alice.get("orgs/acme/memberships/alice").await, 200).json();
    assert_eq!(kept["role"], "admin");
    expect(alice.get("orgs/acme/memberships/carol").await, 404);
    assert_eq!(deliveries(&server).await, Vec::new());
}

#[tokio::test]
async fn membership_writes_refuse_values_outside_the_description() {
    // Given acme's owner alice, its member bob, and carol outside it
    let server = setup().start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    let own = "user/memberships/orgs/acme";

    // When a membership gets a role or a state the description does not list, or names an org
    let role = alice
        .call_json(
            Method::PUT,
            "orgs/acme/memberships/carol",
            &json!({"role": "billing_manager"}),
        )
        .await;
    let org = alice
        .call_json(Method::PUT, "orgs/acme/memberships/acme-sso", &json!({}))
        .await;
    let null_role = alice
        .call_json(
            Method::PUT,
            "orgs/acme/memberships/carol",
            &json!({"role": null}),
        )
        .await;
    let state = bob
        .call_json(Method::PATCH, own, &json!({"state": "pending"}))
        .await;
    let stateless = bob.call_json(Method::PATCH, own, &json!({})).await;
    let uninvited = carol
        .call_json(Method::PATCH, own, &json!({"state": "active"}))
        .await;

    // Then each is a 422, a user without an invitation has nothing to accept, and nobody joined
    for answer in [role, org, null_role, state, stateless] {
        assert_eq!(
            answer.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{:?}",
            answer.body
        );
    }
    assert_eq!(uninvited.status, StatusCode::NOT_FOUND);
    expect(alice.get("orgs/acme/memberships/carol").await, 404);
    let unchanged = expect(
        bob.call_json(Method::PATCH, own, &json!({"state": "active"}))
            .await,
        200,
    )
    .json();
    assert_eq!(unchanged["role"], "member");
    assert_eq!(deliveries(&server).await, Vec::new());
}

#[tokio::test]
async fn an_app_user_token_needs_the_members_permission_for_the_users_own_membership() {
    // Given bob's user token of the fixture App, whose installation on acme has no members permission
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .start()
        .await;
    add_token(
        &server,
        BOB_APP_TOKEN,
        TokenKind::User,
        Some(fixture::BOB_ID),
    );
    let bob = as_user(&server, BOB_APP_TOKEN);
    let own = "user/memberships/orgs/acme";
    let public = "orgs/acme/public_members/bob";

    // When it reads or writes bob's own membership
    let answers = [
        (bob.get(own).await, "members=read"),
        (
            bob.call_json(Method::PATCH, own, &json!({"state": "active"}))
                .await,
            "members=write",
        ),
        (bob.call(Method::PUT, public).await, "members=write"),
        (bob.call(Method::DELETE, public).await, "members=write"),
    ];

    // Then GitHub answers 403 and names the permission
    for (answer, permission) in answers {
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{:?}", answer.body);
        assert_eq!(answer.header("x-accepted-github-permissions"), permission);
    }
    let anonymous = GoGithub::new(&server);
    expect(anonymous.get(public).await, 404);
}

#[tokio::test]
async fn an_owner_updates_the_organization_and_sees_its_settings() {
    // Given acme, its owner alice with and without the admin:org scope, and its member bob
    let server = setup().start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let owner = as_user(&server, OWNER_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let anonymous = GoGithub::new(&server);
    let before = expect(anonymous.get("orgs/acme").await, 200).json();
    assert_eq!(before["name"], "Acme");
    assert_eq!(before["type"], "Organization");
    assert_eq!(before["has_organization_projects"], true);

    // When alice updates the profile and settings
    let updated = expect(
        alice
            .call_json(
                Method::PATCH,
                "orgs/acme",
                &json!({
                    "name": "Acme Corp", "description": "Anvils", "company": "Acme",
                    "blog": "https://acme.example.com", "location": "Desert",
                    "email": "hello@acme.example.com", "twitter_username": "acme",
                    "billing_email": "billing@acme.example.com",
                    "has_organization_projects": false,
                    "default_repository_permission": "none",
                    "members_can_create_repositories": false,
                    "members_allowed_repository_creation_type": "none",
                }),
            )
            .await,
        200,
    )
    .json();

    // Then the answer and the owner's read hold them, with the fields only an owner sees
    let full = expect(owner.get("orgs/acme").await, 200).json();
    for body in [&updated, &full] {
        assert_eq!(body["login"], "acme");
        assert_eq!(body["name"], "Acme Corp");
        assert_eq!(body["description"], "Anvils");
        assert_eq!(body["company"], "Acme");
        assert_eq!(body["blog"], "https://acme.example.com");
        assert_eq!(body["location"], "Desert");
        assert_eq!(body["email"], "hello@acme.example.com");
        assert_eq!(body["twitter_username"], "acme");
        assert_eq!(body["billing_email"], "billing@acme.example.com");
        assert_eq!(body["has_organization_projects"], false);
        assert_eq!(body["has_repository_projects"], true);
        assert_eq!(body["default_repository_permission"], "none");
        assert_eq!(body["members_can_create_repositories"], false);
        assert_eq!(body["members_allowed_repository_creation_type"], "none");
        assert_eq!(body["members_can_create_pages"], true);
        assert_eq!(body["total_private_repos"], 1);
        assert_eq!(body["public_repos"], 1);
        assert_eq!(body["plan"]["filled_seats"], 2);
    }

    // And the owner sees them with any organization scope, as live `GET /orgs/{org}` shows
    // an owner with `read:org` and `repo`
    let scoped = expect(alice.get("orgs/acme").await, 200).json();
    assert_eq!(scoped["billing_email"], "billing@acme.example.com");
    assert_eq!(
        scoped["secret_scanning_enabled_for_new_repositories"],
        false
    );

    // And a member sees the settings and the plan without the owner's fields, as live
    // `GET /orgs/{org}` shows a member
    let member = expect(bob.get("orgs/acme").await, 200).json();
    assert_eq!(member["members_can_create_repositories"], false);
    assert_eq!(member["total_private_repos"], 1);
    assert_eq!(member["plan"]["name"], "free");
    for null in [
        "billing_email",
        "collaborators",
        "disk_usage",
        "private_gists",
        "default_repository_permission",
        "two_factor_requirement_enabled",
    ] {
        assert_eq!(member.get(null), Some(&Value::Null), "{null}: {member}");
    }
    assert!(
        member
            .get("secret_scanning_enabled_for_new_repositories")
            .is_none(),
        "{member}"
    );

    // And a caller outside the organization, or a token without an organization scope, sees the public part
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    let unscoped = as_user(&server, GIST_TOKEN);
    for client in [&anonymous, &carol, &unscoped] {
        let public = expect(client.get("orgs/acme").await, 200).json();
        assert_eq!(public["name"], "Acme Corp");
        assert_eq!(public["has_organization_projects"], false);
        for hidden in ["billing_email", "plan", "default_repository_permission"] {
            assert!(public.get(hidden).is_none(), "{hidden}: {public}");
        }
    }

    // And a later update keeps what it does not name, and null clears a profile field
    let cleared = expect(
        alice
            .call_json(Method::PATCH, "orgs/acme", &json!({"company": null}))
            .await,
        200,
    )
    .json();
    assert_eq!(cleared["company"], Value::Null);
    assert_eq!(cleared["default_repository_permission"], "none");
    assert_eq!(cleared["description"], "Anvils");
}

#[tokio::test]
async fn the_newer_api_version_leaves_out_the_removed_custom_link_setting() {
    // Given acme's owner alice and the setting that the 2026-03-10 description removes
    let server = setup().start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let custom_link_flag = "secret_scanning_push_protection_custom_link_enabled";
    let mut version = HeaderMap::new();
    version.insert(
        "x-github-api-version",
        HeaderValue::from_static("2026-03-10"),
    );

    // When she reads the organization with the default version and with 2026-03-10
    let older = expect(alice.get("orgs/acme").await, 200).json();
    let newer = expect(
        alice.call_headers(Method::GET, "orgs/acme", version).await,
        200,
    )
    .json();

    // Then only the default version holds it, as live `GET /orgs/{org}` answers, and both hold the link
    assert_eq!(older[custom_link_flag], false);
    assert!(newer.get(custom_link_flag).is_none(), "{newer}");
    for body in [&older, &newer] {
        assert_eq!(
            body.get("secret_scanning_push_protection_custom_link"),
            Some(&Value::Null)
        );
    }
}

#[tokio::test]
async fn an_unchanged_organization_answers_304_to_its_last_modified_time() {
    // Given acme and the Last-Modified time of its read
    let server = setup().start().await;
    let anonymous = GoGithub::new(&server);
    let first = expect(anonymous.get("orgs/acme").await, 200);
    let modified = first.header("last-modified").to_owned();
    assert_ne!(modified, "");

    // When it is read again with that time in If-Modified-Since
    let mut since = HeaderMap::new();
    since.insert(
        "if-modified-since",
        HeaderValue::from_str(&modified).unwrap(),
    );
    let again = anonymous
        .call_headers(Method::GET, "orgs/acme", since)
        .await;

    // Then the unchanged organization answers 304 without a body, as live `GET /orgs/cli` does
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);
    assert!(again.body.is_empty());
}

#[tokio::test]
async fn an_installation_that_only_reads_the_administration_cannot_update() {
    // Given an installation on acme with organization administration read
    let server = setup_with(&[("organization_administration", "read")])
        .start()
        .await;
    add_token(&server, INSTALLATION_TOKEN, TokenKind::Installation, None);
    let installation = as_user(&server, INSTALLATION_TOKEN);

    // When it updates the organization
    let refused = installation
        .call_json(Method::PATCH, "orgs/acme", &json!({"location": "Mesa"}))
        .await;

    // Then GitHub answers 403 and names the write permission, and nothing changed
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{:?}", refused.body);
    assert_eq!(
        refused.header("x-accepted-github-permissions"),
        "organization_administration=write"
    );
    let organization = expect(installation.get("orgs/acme").await, 200).json();
    assert_eq!(organization["location"], Value::Null);
}

#[tokio::test]
async fn an_organization_update_refuses_a_member_and_an_unlisted_value() {
    // Given acme's owner alice and its member bob
    let server = setup().start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);

    // When bob updates acme, and alice sends values the description does not allow
    let by_member = bob
        .call_json(Method::PATCH, "orgs/acme", &json!({"description": "mine"}))
        .await;
    let choice = alice
        .call_json(
            Method::PATCH,
            "orgs/acme",
            &json!({"description": "half", "default_repository_permission": "maintain"}),
        )
        .await;
    let flag = alice
        .call_json(
            Method::PATCH,
            "orgs/acme",
            &json!({"members_can_create_repositories": "yes"}),
        )
        .await;
    let text = alice
        .call_json(Method::PATCH, "orgs/acme", &json!({"name": 7}))
        .await;

    // Then each is refused, a refused update writes none of its fields, and an absent org is 404
    assert_eq!(by_member.status, StatusCode::FORBIDDEN);
    for answer in [choice, flag, text] {
        assert_eq!(
            answer.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{:?}",
            answer.body
        );
        assert_eq!(answer.json()["errors"][0]["resource"], "Organization");
    }
    let kept = expect(alice.get("orgs/acme").await, 200).json();
    assert_ne!(kept["description"], "half");
    assert_eq!(kept["name"], "Acme");
    expect(alice.get("orgs/absent").await, 404);
    expect(alice.get("orgs/alice").await, 404);
}

#[tokio::test]
async fn an_organization_route_on_a_users_login_is_not_found() {
    // Given alice, a user, with a token that holds admin:org
    let server = setup().start().await;
    let alice = as_user(&server, OWNER_TOKEN);

    // When alice reads organization resources under her own login and under bob's
    let answers = [
        alice.get("orgs/alice/actions/secrets").await,
        alice.get("orgs/alice/actions/variables").await,
        alice.get("orgs/bob/actions/secrets").await,
    ];

    // Then each answers 404, as live GitHub answers GET orgs/octocat/actions/secrets for a
    // user's login (2026-12-06)
    for answer in answers {
        expect(answer, 404);
    }
}

#[tokio::test]
async fn the_organization_list_pages_by_the_last_id() {
    // Given the fixture's organizations acme and acme-sso
    let server = setup().start().await;
    let anonymous = GoGithub::new(&server);

    // When the first page of one organization is read, and then the page after it
    let first = anonymous.get("organizations?per_page=1").await;
    let second = anonymous
        .get(&format!(
            "organizations?per_page=1&since={}",
            fixture::ORG_ID
        ))
        .await;

    // Then each page holds the next organization by ID, and links as live `GET /organizations` does
    assert_eq!(logins(&first), ["acme"]);
    assert_eq!(first.json()[0]["id"], fixture::ORG_ID);
    let link = first.header("link");
    let next = format!(
        "<{}organizations?per_page=1&since={}>; rel=\"next\"",
        anonymous.base(),
        fixture::ORG_ID
    );
    let start = format!(
        "<{}organizations{{?since}}>; rel=\"first\"",
        anonymous.base()
    );
    assert_eq!(link, format!("{next}, {start}"));
    assert_eq!(logins(&second), ["acme-sso"]);

    // And a cursor is read as its leading digits, and one past every ID gives an empty page
    // that still links to the start, as live `since=123abc` and `since=9223372036854775808` do
    let lenient = anonymous
        .get(&format!(
            "organizations?per_page=1&since={}abc",
            fixture::ORG_ID
        ))
        .await;
    assert_eq!(logins(&lenient), ["acme-sso"]);
    let signed = anonymous
        .get(&format!(
            "organizations?per_page=1&since=%2B{}",
            fixture::ORG_ID
        ))
        .await;
    assert_eq!(logins(&signed), ["acme-sso"]);
    let grouped = anonymous.get("organizations?per_page=1&since=2_001").await;
    assert_eq!(logins(&grouped), ["acme-sso"]);
    let past = anonymous
        .get("organizations?since=9223372036854775808&per_page=1")
        .await;
    assert_eq!(logins(&past), Vec::<String>::new());
    assert_eq!(past.header("link"), start);
    let all = logins(&anonymous.get("organizations").await);
    assert_eq!(&all[..2], ["acme", "acme-sso"]);
    assert!(!all.iter().any(|login| login == "alice"));
}

#[tokio::test]
async fn deleting_an_organization_drops_its_settings() {
    // Given an organization with a changed setting and a public member
    let server = setup()
        .entry(json!({
            "kind": "org", "id": DOOMED_ORG_ID, "login": "doomed",
            "members": [{"login": "alice", "role": "admin"}],
        }))
        .start()
        .await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    expect(
        alice
            .call_json(
                Method::PATCH,
                "orgs/doomed",
                &json!({"has_repository_projects": false}),
            )
            .await,
        200,
    );
    expect(
        alice
            .call(Method::PUT, "orgs/doomed/public_members/alice")
            .await,
        204,
    );
    let stored = || {
        server
            .server
            .services()
            .store
            .view(|tx| Ok(tx.table::<OrgSettings>().holds(DOOMED_ORG_ID)))
            .unwrap_or_else(|error| panic!("{error}"))
    };
    assert!(stored());

    // When the organization is deleted
    let deleted = server.admin(Method::DELETE, "org/doomed", None).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);

    // Then no row of it is left
    assert!(!stored());
    expect(alice.get("orgs/doomed").await, 404);
    assert_eq!(
        logins(&alice.get("users/alice/orgs").await),
        Vec::<String>::new()
    );
    let memberships = expect(alice.get("user/memberships/orgs").await, 200).json();
    assert!(
        memberships
            .as_array()
            .is_some_and(|list| list.iter().all(|m| m["organization"]["login"] != "doomed")),
        "{memberships}"
    );
}

fn record_sso(server: &TestServer, user_id: i64) {
    server
        .server
        .services()
        .store
        .update(|tx| hubdouble_auth::record_sso(tx, user_id, fixture::SSO_ORG_ID))
        .unwrap_or_else(|error| panic!("{error}"));
}

#[tokio::test]
async fn an_sso_org_refuses_a_token_without_sso_for_it() {
    // Given acme-sso, which enforces SSO, with its owner alice, its member bob and the invited carol, none with SSO for it
    let server = setup()
        .entry(json!({"kind": "org_membership", "org": "acme-sso", "login": "bob"}))
        .entry(json!({
            "kind": "org_membership", "org": "acme-sso", "login": "carol", "state": "pending",
        }))
        .start()
        .await;
    let owner = as_user(&server, OWNER_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    let public = "orgs/acme-sso/public_members/bob";
    let own = "user/memberships/orgs/acme-sso";
    let active = json!({"state": "active"});

    // When each writes their own membership, and a member reads the members or the organization
    let refused = [
        bob.call(Method::PUT, public).await,
        bob.call(Method::DELETE, public).await,
        carol.call_json(Method::PATCH, own, &active).await,
        carol.get(own).await,
        bob.get("orgs/acme-sso/members").await,
        owner.get("orgs/acme-sso").await,
    ];
    let listed = bob.get("user/memberships/orgs").await;
    let outsider = as_user(&server, GIST_TOKEN);
    assert_eq!(
        logins(&carol.get("orgs/acme-sso/members").await),
        logins(&outsider.get("orgs/acme-sso/public_members").await)
    );
    let public_view = expect(carol.get("orgs/acme-sso").await, 200).json();
    assert!(public_view.get("billing_email").is_none(), "{public_view}");

    // Then each is refused with the SSO link, a user outside the organization reads its public
    // part, and the membership list leaves the org out and names it
    for answer in refused {
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{:?}", answer.body);
        assert!(
            answer.header("x-github-sso").starts_with("required; url="),
            "{}",
            answer.header("x-github-sso")
        );
    }
    assert_eq!(listed.status, StatusCode::OK);
    let memberships = listed.json();
    assert_eq!(memberships.as_array().map(Vec::len), Some(1));
    assert_eq!(memberships[0]["organization"]["login"], "acme");
    assert_eq!(
        listed.header("x-github-sso"),
        format!("partial-results; organizations={}", fixture::SSO_ORG_ID)
    );

    // When each records SSO for the org
    for user in [fixture::ALICE_ID, fixture::BOB_ID, fixture::CAROL_ID] {
        record_sso(&server, user);
    }

    // Then the same requests pass
    expect(bob.call(Method::PUT, public).await, 204);
    let accepted = expect(carol.call_json(Method::PATCH, own, &active).await, 200).json();
    assert_eq!(accepted["state"], "active");
    let listed = bob.get("user/memberships/orgs").await;
    assert_eq!(listed.json().as_array().map(Vec::len), Some(2));
    assert_eq!(listed.header("x-github-sso"), "");
    let organization = expect(owner.get("orgs/acme-sso").await, 200).json();
    assert!(
        organization.get("billing_email").is_some(),
        "{organization}"
    );
}

#[tokio::test]
async fn a_removal_revokes_the_members_sso_for_the_organization() {
    // Given acme-sso, which enforces SSO, with its owner alice and its member bob, both with SSO for it
    let server = setup()
        .entry(json!({"kind": "org_membership", "org": "acme-sso", "login": "bob"}))
        .start()
        .await;
    for user in [fixture::ALICE_ID, fixture::BOB_ID] {
        record_sso(&server, user);
    }
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let own = "user/memberships/orgs/acme-sso";
    expect(bob.get(own).await, 200);

    // When alice removes bob and invites him again
    expect(
        alice
            .call(Method::DELETE, "orgs/acme-sso/members/bob")
            .await,
        204,
    );
    expect(
        alice
            .call_json(Method::PUT, "orgs/acme-sso/memberships/bob", &json!({}))
            .await,
        200,
    );

    // Then his token needs SSO for the organization again, as GitHub revokes it with the removal
    let refused = bob.get(own).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(
        refused.header("x-github-sso").starts_with("required; url="),
        "{}",
        refused.header("x-github-sso")
    );
    record_sso(&server, fixture::BOB_ID);
    let invited = expect(bob.get(own).await, 200).json();
    assert_eq!(invited["state"], "pending");
}

#[tokio::test]
async fn a_user_without_a_membership_gets_no_sso_challenge_on_their_own_membership() {
    // Given acme-sso, which enforces SSO, and dave, who has no membership or invitation there and no SSO for it
    let server = setup()
        .entry(json!({
            "kind": "user", "login": "dave",
            "tokens": [{"token": DAVE_TOKEN, "scopes": ORG_WRITER}],
        }))
        .start()
        .await;
    let dave = as_user(&server, DAVE_TOKEN);
    let own = "user/memberships/orgs/acme-sso";
    let public = "orgs/acme-sso/public_members/dave";

    // When he reads and writes his own membership
    let read = dave.get(own).await;
    let accepted = dave
        .call_json(Method::PATCH, own, &json!({"state": "active"}))
        .await;
    let publicized = dave.call(Method::PUT, public).await;
    let concealed = dave.call(Method::DELETE, public).await;

    // Then he gets the answers of a user without a membership, as the description says for a
    // user who is not affiliated with the organization, and no SSO link that he could not use
    assert_eq!(read.status, StatusCode::NOT_FOUND);
    assert_eq!(accepted.status, StatusCode::NOT_FOUND);
    assert_eq!(publicized.status, StatusCode::FORBIDDEN);
    assert_eq!(concealed.status, StatusCode::NO_CONTENT);
    for answer in [read, accepted, publicized, concealed] {
        assert_eq!(answer.header("x-github-sso"), "");
    }
}

#[tokio::test]
async fn membership_routes_need_an_organization_scope_of_a_classic_token() {
    // Given acme's owner alice with a token that only reads organizations, and one without an organization scope
    let server = setup().start().await;
    let reader = as_user(&server, READ_ORG_TOKEN);
    let unscoped = as_user(&server, GIST_TOKEN);
    let alice = as_user(&server, fixture::ALICE_TOKEN);

    // When the reading token reads and writes memberships
    let read = reader.get("orgs/acme/memberships/bob").await;
    let writes = [
        reader
            .call_json(Method::PUT, "orgs/acme/memberships/carol", &json!({}))
            .await,
        reader.call(Method::DELETE, "orgs/acme/members/bob").await,
        reader
            .call(Method::PUT, "orgs/acme/public_members/alice")
            .await,
        reader
            .call_json(
                Method::PATCH,
                "user/memberships/orgs/acme",
                &json!({"state": "active"}),
            )
            .await,
    ];

    // Then it reads, and each write is refused with the scopes that write memberships
    assert_eq!(read.status, StatusCode::OK);
    for answer in writes {
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{:?}", answer.body);
        assert_eq!(
            answer.header("x-accepted-oauth-scopes"),
            "admin:org, write:org"
        );
    }
    expect(alice.get("orgs/acme/memberships/carol").await, 404);
    expect(alice.get("orgs/acme/members/bob").await, 204);

    // And the token without an organization scope reads only the lists that live GitHub serves to any token
    for path in [
        "orgs/acme/memberships/bob",
        "user/memberships/orgs",
        "user/memberships/orgs/acme",
    ] {
        let answer = unscoped.get(path).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(
            answer.header("x-accepted-oauth-scopes"),
            "admin:org, read:org, repo, user, write:org"
        );
    }
    for path in ["orgs/acme/members", "orgs/acme/public_members", "orgs/acme"] {
        expect(unscoped.get(path).await, 200);
    }

    // And it sees no concealed member, though alice is an owner, while her scoped token does
    assert_eq!(
        logins(&unscoped.get("orgs/acme/members").await),
        Vec::<String>::new()
    );
    assert_eq!(
        logins(&alice.get("orgs/acme/members").await),
        ["alice", "bob"]
    );
}

#[tokio::test]
async fn an_app_sees_the_private_organization_fields_its_permissions_cover() {
    // Given an installation on acme and alice's user token of the App, without the organization administration permission
    let server = setup().start().await;
    add_token(&server, INSTALLATION_TOKEN, TokenKind::Installation, None);
    add_token(
        &server,
        ALICE_APP_TOKEN,
        TokenKind::User,
        Some(fixture::ALICE_ID),
    );

    // When each reads the organization
    for token in [INSTALLATION_TOKEN, ALICE_APP_TOKEN] {
        let organization = expect(as_user(&server, token).get("orgs/acme").await, 200).json();

        // Then it gets what a member sees, without the plan
        assert_eq!(organization["login"], "acme");
        assert_eq!(organization["total_private_repos"], 1);
        assert_eq!(organization.get("billing_email"), Some(&Value::Null));
        assert!(organization.get("plan").is_none(), "{organization}");
    }

    // Given the App with organization administration, and without the organization plan permission
    let server = setup_with(&[("organization_administration", "write")])
        .start()
        .await;
    add_token(&server, INSTALLATION_TOKEN, TokenKind::Installation, None);
    let installation = as_user(&server, INSTALLATION_TOKEN);

    // When the installation updates and reads the organization
    let updated = expect(
        installation
            .call_json(Method::PATCH, "orgs/acme", &json!({"location": "Mesa"}))
            .await,
        200,
    )
    .json();
    let read = expect(installation.get("orgs/acme").await, 200).json();

    // Then both answers hold the private fields without the plan
    for organization in [&updated, &read] {
        assert_eq!(organization["location"], "Mesa");
        assert_eq!(organization["total_private_repos"], 1);
        assert_eq!(organization["members_can_create_teams"], true);
        assert!(
            organization.get("billing_email").is_some(),
            "{organization}"
        );
        assert!(organization.get("plan").is_none(), "{organization}");
    }

    // Given the App with the organization plan permission and no other organization permission
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for mut entry in fixture::seed() {
        if matches!(entry["kind"].as_str(), Some("app" | "installation")) {
            entry["permissions"]["organization_plan"] = json!("read");
        }
        builder = builder.entry(entry);
    }
    let server = builder.start().await;
    add_token(&server, INSTALLATION_TOKEN, TokenKind::Installation, None);

    // Then the installation reads the plan beside the public part
    let organization = expect(
        as_user(&server, INSTALLATION_TOKEN).get("orgs/acme").await,
        200,
    )
    .json();
    assert_eq!(organization["plan"]["name"], "free");
    assert!(
        organization.get("total_private_repos").is_none(),
        "{organization}"
    );
}

#[tokio::test]
async fn an_installation_without_the_members_permission_lists_public_members() {
    // Given the fixture installation on acme, which has no members permission, and alice as a public member
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(json!({
            "kind": "org_membership", "org": "acme", "login": "alice", "public": true,
        }))
        .start()
        .await;
    add_token(&server, INSTALLATION_TOKEN, TokenKind::Installation, None);

    let installation = as_user(&server, INSTALLATION_TOKEN);

    // When it lists the public members, the members, and reads the organization
    let public = installation.get("orgs/acme/public_members").await;
    let members = installation.get("orgs/acme/members").await;
    let organization = expect(installation.get("orgs/acme").await, 200).json();

    // Then it gets the public resources, as the docs allow without the permission, and not the concealed bob
    assert_eq!(logins(&public), ["alice"]);
    assert_eq!(logins(&members), ["alice"]);
    assert!(
        organization.get("total_private_repos").is_none(),
        "{organization}"
    );
}

#[tokio::test]
async fn a_removed_member_loses_a_private_fork_of_an_organization_repository() {
    // Given bob, a member of acme, with a private fork of acme/private and a repository of his own
    let server = setup()
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "copy", "visibility": "private",
            "fork_of": "acme/private",
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "own", "visibility": "private",
            "files": {"README.md": "# own\n"},
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "shared", "visibility": "private",
            "fork_of": "acme/private",
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "deeper", "visibility": "private",
            "fork_of": "bob/shared",
        }))
        .entry(json!({
            "kind": "repository", "owner": "carol", "name": "onward", "visibility": "private",
            "fork_of": "bob/deeper",
        }))
        .entry(json!({
            "kind": "repository", "owner": "carol", "name": "mirror", "visibility": "private",
            "fork_of": "acme/private",
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "side", "visibility": "private",
            "fork_of": "carol/mirror",
        }))
        .entry(json!({
            "kind": "repository", "owner": "carol", "name": "lent", "visibility": "private",
            "fork_of": "acme/private",
            "collaborators": [{"login": "bob", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "org", "login": "partner",
            "members": [{"login": "alice", "role": "admin"}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "partner", "name": "mirror", "visibility": "private",
            "fork_of": "acme/private",
            "collaborators": [{"login": "bob", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "work", "visibility": "private",
            "fork_of": "partner/mirror",
        }))
        .start()
        .await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    expect(bob.get("repos/bob/copy").await, 200);
    expect(bob.get("repos/carol/lent").await, 200);

    // When alice removes bob
    expect(
        alice.call(Method::DELETE, "orgs/acme/members/bob").await,
        204,
    );

    // Then the fork is gone, as hubdouble models the lost access, and his own repository stays
    expect(bob.get("repos/bob/copy").await, 404);
    expect(bob.get("repos/bob/own").await, 200);

    // And a fork that another account forked is gone too, while that account keeps its repository
    expect(bob.get("repos/bob/shared").await, 404);
    expect(bob.get("repos/bob/deeper").await, 404);
    let onward = expect(carol.get("repos/carol/onward").await, 200).json();
    assert_eq!(onward["fork"], true);
    assert_eq!(onward["parent"]["full_name"], "acme/private");
    assert_eq!(onward["source"]["full_name"], "acme/private");

    // And bob loses his fork of another user's fork
    expect(bob.get("repos/bob/side").await, 404);
    expect(carol.get("repos/carol/mirror").await, 200);

    // And bob loses his grant on another user's private fork of the organization's repository
    expect(bob.get("repos/carol/lent").await, 404);
    expect(carol.get("repos/carol/lent").await, 200);

    // And he keeps his grant on another organization's fork and his own fork of it
    expect(bob.get("repos/partner/mirror").await, 200);
    expect(bob.get("repos/bob/work").await, 200);
}

#[tokio::test]
async fn a_removal_keeps_a_private_fork_of_a_public_organization_repository() {
    // Given bob, a member of acme, with a private fork of the public acme/public and a grant
    // on carol's private fork of it
    let server = setup()
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "hidden", "visibility": "private",
            "fork_of": "acme/public",
        }))
        .entry(json!({
            "kind": "repository", "owner": "carol", "name": "shown", "visibility": "private",
            "fork_of": "acme/public",
            "collaborators": [{"login": "bob", "permission": "read"}],
        }))
        .start()
        .await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let bob = as_user(&server, fixture::BOB_TOKEN);

    // When alice removes bob
    expect(
        alice.call(Method::DELETE, "orgs/acme/members/bob").await,
        204,
    );

    // Then both stay, as a removal takes only the access to the organization's private repositories
    expect(bob.get("repos/bob/hidden").await, 200);
    expect(bob.get("repos/carol/shown").await, 200);
}

#[tokio::test]
async fn an_installation_that_only_reads_members_cannot_write_memberships() {
    // Given an installation on acme with members read
    let server = setup_with(&[("members", "read")]).start().await;
    add_token(&server, INSTALLATION_TOKEN, TokenKind::Installation, None);
    let installation = as_user(&server, INSTALLATION_TOKEN);

    // When it invites a user and removes a member through both routes
    let refused = [
        installation
            .call_json(Method::PUT, "orgs/acme/memberships/carol", &json!({}))
            .await,
        installation
            .call(Method::DELETE, "orgs/acme/members/bob")
            .await,
        installation
            .call(Method::DELETE, "orgs/acme/memberships/bob")
            .await,
    ];

    // Then GitHub answers 403 and names the write permission, and the memberships stay as they were
    for answer in refused {
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{:?}", answer.body);
        assert_eq!(
            answer.header("x-accepted-github-permissions"),
            "members=write"
        );
    }
    expect(installation.get("orgs/acme/memberships/bob").await, 200);
    expect(installation.get("orgs/acme/memberships/carol").await, 404);
}

#[tokio::test]
async fn a_removal_sends_member_removed_for_a_grant_on_another_users_fork() {
    // Given bob, a member of acme, with a direct grant on carol's private fork of acme/private,
    // and a webhook of that fork for the member event
    let server = setup()
        .entry(json!({
            "kind": "repository", "owner": "carol", "name": "lent", "visibility": "private",
            "fork_of": "acme/private",
            "collaborators": [{"login": "bob", "permission": "read"}],
        }))
        .start()
        .await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    let hook = carol
        .post(
            "repos/carol/lent/hooks",
            &json!({
                "name": "web", "events": ["member"],
                "config": {
                    "url": server.receiver.url(), "content_type": "json",
                    "secret": fixture::WEBHOOK_SECRET,
                },
            }),
        )
        .await;
    assert_eq!(hook.status, StatusCode::CREATED, "{:?}", hook.body);
    let drained = server.admin(Method::POST, "hooks/drain", None).await;
    assert_eq!(drained.status, StatusCode::NO_CONTENT);
    server.receiver.received().await;

    // When alice removes bob from acme
    expect(
        alice.call(Method::DELETE, "orgs/acme/members/bob").await,
        204,
    );

    // Then the fork's webhook gets a signed member removed delivery for bob
    let sent = deliveries(&server).await;
    let removed: Vec<&Value> = sent
        .iter()
        .filter(|(name, payload)| {
            name == "member.removed" && payload["repository"]["full_name"] == "carol/lent"
        })
        .map(|(_, payload)| payload)
        .collect();
    assert_eq!(removed.len(), 1, "{sent:?}");
    assert_eq!(removed[0]["member"]["id"], fixture::BOB_ID);
    assert_eq!(removed[0]["sender"]["id"], fixture::ALICE_ID);
}

#[tokio::test]
async fn a_write_refuses_a_body_that_is_not_an_object_and_a_long_description() {
    // Given acme's owner alice, its member bob, and the invited carol
    let server = setup()
        .entry(json!({
            "kind": "org_membership", "org": "acme", "login": "carol", "state": "pending",
        }))
        .start()
        .await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);

    // When a membership write sends an array where the description has an object
    let role = alice
        .call_json(Method::PUT, "orgs/acme/memberships/bob", &json!(["admin"]))
        .await;
    let state = carol
        .call_json(
            Method::PATCH,
            "user/memberships/orgs/acme",
            &json!(["active"]),
        )
        .await;

    // Then each is refused and no membership changed
    for answer in [role, state] {
        assert!(answer.status.is_client_error(), "{:?}", answer.body);
    }
    let bob = expect(alice.get("orgs/acme/memberships/bob").await, 200).json();
    assert_eq!(bob["role"], "member");
    let invited = expect(alice.get("orgs/acme/memberships/carol").await, 200).json();
    assert_eq!(invited["state"], "pending");

    // When the description of the organization is at and past the 160 characters of its description
    let longest = "a".repeat(160);
    let kept = alice
        .call_json(Method::PATCH, "orgs/acme", &json!({"description": longest}))
        .await;
    let too_long = alice
        .call_json(
            Method::PATCH,
            "orgs/acme",
            &json!({"description": "a".repeat(161)}),
        )
        .await;

    // Then only the first is written
    assert_eq!(kept.status, StatusCode::OK);
    assert_eq!(too_long.status, StatusCode::UNPROCESSABLE_ENTITY);
    let organization = expect(alice.get("orgs/acme").await, 200).json();
    assert_eq!(organization["description"], longest);

    // And a repository creation type of none overrides the setting that lets members create repositories
    let closed = expect(
        alice
            .call_json(
                Method::PATCH,
                "orgs/acme",
                &json!({"members_allowed_repository_creation_type": "none"}),
            )
            .await,
        200,
    )
    .json();
    assert_eq!(closed["members_can_create_repositories"], false);
    assert_eq!(closed["members_can_create_public_repositories"], false);
    assert_eq!(closed["members_can_create_private_repositories"], false);

    // And the type follows the two settings, as live `GET /orgs/{org}` answers `public` for
    // public repositories only
    let public_only = expect(
        alice
            .call_json(
                Method::PATCH,
                "orgs/acme",
                &json!({"members_can_create_public_repositories": true}),
            )
            .await,
        200,
    )
    .json();
    assert_eq!(
        public_only["members_allowed_repository_creation_type"],
        "public"
    );
    assert_eq!(public_only["members_can_create_repositories"], true);

    // And a value for the create setting in the same body is kept
    let named = expect(
        alice
            .call_json(
                Method::PATCH,
                "orgs/acme",
                &json!({
                    "members_can_create_repositories": false,
                    "members_can_create_private_repositories": true,
                }),
            )
            .await,
        200,
    )
    .json();
    assert_eq!(named["members_can_create_repositories"], false);
    assert_eq!(named["members_allowed_repository_creation_type"], "all");
}
