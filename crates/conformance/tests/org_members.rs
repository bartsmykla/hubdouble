use std::collections::BTreeMap;

use http::{Method, StatusCode};
use hubdouble_api_orgs::OrgSettings;
use hubdouble_model::{Timestamp, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, Builder, GoGithub, TestServer, fixture, validate};
use serde_json::{Value, json};

const OWNER_TOKEN: &str = "ghp_a11ce_with_admin_org_conformance";
const INSTALLATION_TOKEN: &str = "ghs_member_writer_conformance";
const BOB_APP_TOKEN: &str = "ghu_bob_of_the_fixture_app";
const DOOMED_ORG_ID: i64 = 2101;
const TEAM_ID: i64 = 6001;

fn setup() -> Builder {
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for mut entry in fixture::seed() {
        match entry["kind"].as_str() {
            Some("app") => {
                entry["events"] = json!(["organization", "membership"]);
                entry["permissions"]["members"] = json!("write");
            }
            Some("installation") => entry["permissions"]["members"] = json!("write"),
            Some("user") if entry["login"] == "alice" => {
                entry["tokens"] = json!([
                    {"token": fixture::ALICE_TOKEN},
                    {"token": OWNER_TOKEN, "scopes": ["admin:org"]},
                ]);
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
    // Given acme, its owner alice, and carol outside it
    let server = setup().start().await;
    let alice = as_user(&server, fixture::ALICE_TOKEN);
    let carol = as_user(&server, fixture::CAROL_TOKEN);
    let membership = "orgs/acme/memberships/carol";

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
    let sent = deliveries(&server).await;
    let names: Vec<&str> = sent.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "organization.member_invited",
            "organization.member_added",
            "organization.member_removed"
        ]
    );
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
    let server = setup().start().await;
    add_token(&server, INSTALLATION_TOKEN, TokenKind::Installation, None);
    let installation = as_user(&server, INSTALLATION_TOKEN);
    let team_membership = "orgs/acme/teams/crew/memberships/bob";
    expect(installation.get(team_membership).await, 200);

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

    for filter in ["2fa_disabled", "2fa_insecure"] {
        // When each lists the members with a two-factor filter
        let path = format!("orgs/acme/members?filter={filter}");
        let for_owner = alice.get(&path).await;
        let for_member = bob.get(&path).await;
        let for_anyone = anonymous.get(&path).await;

        // Then the owner gets a list and the others GitHub's 422
        assert_eq!(logins(&for_owner), Vec::<String>::new());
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
    let state = bob
        .call_json(Method::PATCH, own, &json!({"state": "pending"}))
        .await;
    let stateless = bob.call_json(Method::PATCH, own, &json!({})).await;
    let uninvited = carol
        .call_json(Method::PATCH, own, &json!({"state": "active"}))
        .await;

    // Then each is a 422, a user without an invitation has nothing to accept, and nobody joined
    for answer in [role, org, state, stateless] {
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

    // And every other caller, an owner's token without admin:org included, sees the public part
    for client in [&anonymous, &bob, &alice] {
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
    assert_eq!(kept["description"], Value::Null);
    assert_eq!(kept["name"], "Acme");
    expect(alice.get("orgs/absent").await, 404);
    expect(alice.get("orgs/alice").await, 404);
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
