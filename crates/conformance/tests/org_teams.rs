use std::collections::BTreeMap;

use http::{HeaderMap, HeaderValue, Method, StatusCode};
use hubdouble_api_orgs::{TeamInvitations, TeamPermissions};
use hubdouble_model::{Access, Timestamp, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::{Answer, Builder, GoGithub, TestServer, fixture, validate};
use serde_json::{Value, json};

const NARROW_USER: &str = "ghu_a11ce_of_an_app_on_acme_public";
const OWNER: &str = "ghp_a11ce_team_owner_conformance";
const BOB: &str = "ghp_b0b_team_member_conformance";
const CAROL: &str = "ghp_ca401_team_outsider_conformance";
const PUBLIC_REPO: &str = "ghp_a11ce_public_repo_only_conformance";
const ORG_ONLY: &str = "ghp_a11ce_admin_org_only_conformance";
const DAVE: &str = "ghp_da7e_fork_owner_conformance";
const BOB_APP: &str = "ghu_b0b_of_a_metadata_only_app";
const ROOT: i64 = 6101;
const CHILD: i64 = 6102;
const CREW: i64 = 6103;
const SSO_TEAM: i64 = 6104;
const WRITER: [&str; 4] = ["repo", "read:org", "write:org", "user"];

fn setup() -> Builder {
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for mut entry in fixture::seed() {
        match entry["kind"].as_str() {
            Some("app") => {
                entry["events"] = json!(["organization", "membership", "team", "team_add"]);
                entry["permissions"]["members"] = json!("write");
                entry["permissions"]["administration"] = json!("write");
            }
            Some("installation") => {
                entry["repository_selection"] = json!("all");
                if let Some(fields) = entry.as_object_mut() {
                    fields.remove("repositories");
                }
                entry["permissions"]["members"] = json!("write");
                entry["permissions"]["administration"] = json!("write");
            }
            Some("user") => {
                let (token, scopes) = match entry["login"].as_str() {
                    Some(fixture::ALICE) => (OWNER, json!(["repo", "admin:org", "user"])),
                    Some(fixture::BOB) => (BOB, json!(WRITER)),
                    _ => (CAROL, json!(WRITER)),
                };
                entry["tokens"] = if entry["login"] == fixture::ALICE {
                    json!([{"token": token, "scopes": scopes},
                           {"token": PUBLIC_REPO, "scopes": ["public_repo"]},
                           {"token": ORG_ONLY, "scopes": ["admin:org"]}])
                } else {
                    json!([{"token": token, "scopes": scopes}])
                };
            }
            _ => {}
        }
        builder = builder.entry(entry);
    }
    builder
        .entry(json!({
            "kind": "team", "id": ROOT, "org": "acme", "name": "Root",
            "privacy": "closed",
            "repositories": [{"repository": "acme/public", "permission": "maintain"}],
        }))
        .entry(json!({
            "kind": "team", "id": CHILD, "org": "acme", "name": "Child", "parent": "root",
            "members": [{"login": "bob", "role": "maintainer"}],
            "repositories": [{"repository": "acme/public", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "team", "id": CREW, "org": "acme", "name": "Crew", "privacy": "closed",
            "permission": "push", "members": [{"login": "bob"}],
        }))
        .entry(json!({
            "kind": "team", "id": SSO_TEAM, "org": "acme-sso", "name": "Guarded",
            "members": [{"login": "alice"}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "acme-sso", "name": "open", "visibility": "public",
            "files": {"README.md": "# open\n"},
        }))
}

fn client(server: &TestServer, token: &str) -> GoGithub {
    GoGithub::new(server).with_token(token)
}

fn expect(answer: Answer, status: u16) -> Answer {
    assert_eq!(answer.status.as_u16(), status, "{:?}", answer.body);
    answer
}

fn ids(answer: &Answer, field: &str) -> Vec<Value> {
    answer
        .json()
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {:?}", answer.body))
        .iter()
        .map(|item| item[field].clone())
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
            let action = payload["action"].as_str().map(str::to_owned);
            assert!(delivery.signed_with(fixture::WEBHOOK_SECRET));
            validate::webhook_payload(&event, action.as_deref(), &payload)
                .unwrap_or_else(|errors| panic!("{event}.{action:?}: {errors:?}"));
            let name = action.map_or_else(|| event.clone(), |a| format!("{event}.{a}"));
            (name, payload)
        })
        .collect()
}

fn names(events: &[(String, Value)]) -> Vec<&str> {
    events.iter().map(|(name, _)| name.as_str()).collect()
}

#[tokio::test]
async fn an_owner_creates_edits_and_deletes_a_team_and_each_write_sends_its_webhooks() {
    // Given acme, its owner alice and its member bob
    let server = setup().start().await;
    let alice = client(&server, OWNER);

    // When alice creates a team under root with bob as maintainer and acme/private, as
    // go-github v93 github/teams.go CreateTeam sends it
    let created = expect(
        alice
            .post(
                "orgs/acme/teams",
                &json!({
                    "name": "Platform Crew", "description": "builds", "privacy": "closed",
                    "maintainers": ["bob"], "repo_names": ["acme/private"],
                    "permission": "push", "parent_team_id": ROOT,
                }),
            )
            .await,
        201,
    )
    .json();

    // Then the team is closed, under root, with alice and bob and the repository
    assert_eq!(created["slug"], "platform-crew");
    assert_eq!(created["parent"]["id"], ROOT);
    assert_eq!(created["privacy"], "closed");
    assert_eq!(created["permission"], "push");
    assert_eq!(created["members_count"], 2);
    let maintainer = alice
        .get("orgs/acme/teams/platform-crew/memberships/bob")
        .await;
    assert_eq!(expect(maintainer, 200).json()["role"], "maintainer");
    let repos = expect(alice.get("orgs/acme/teams/platform-crew/repos").await, 200);
    let roles: Vec<(Value, Value)> = repos
        .json()
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| (r["full_name"].clone(), r["role_name"].clone()))
        .collect();
    assert_eq!(
        roles,
        [
            (json!("acme/public"), json!("maintain")),
            (json!("acme/private"), json!("write"))
        ]
    );
    let events = deliveries(&server).await;
    assert_eq!(
        names(&events),
        [
            "team.created",
            "membership.added",
            "membership.added",
            "team.added_to_repository",
            "team_add"
        ]
    );
    assert_eq!(events[0].1["team"]["parent"]["id"], ROOT);
    assert_eq!(events[1].1["member"]["id"], fixture::ALICE_ID);
    assert_eq!(events[2].1["member"]["id"], fixture::BOB_ID);
    assert_eq!(events[4].1["repository"]["id"], fixture::PRIVATE_REPO_ID);
    assert_eq!(events[4].1["team"]["slug"], "platform-crew");

    // When alice renames it, moves it out of root, turns its notifications off and its
    // permission to admin, and then sends the same edit again
    let edit = json!({"name": "Core", "parent_team_id": null, "permission": "admin",
                      "notification_setting": "notifications_disabled"});
    let path = "orgs/acme/teams/platform-crew";
    let edited = expect(alice.call_json(Method::PATCH, path, &edit).await, 201).json();
    expect(
        alice
            .call_json(Method::PATCH, "orgs/acme/teams/core", &edit)
            .await,
        200,
    );

    // Then the change answers 201 and the repeat 200, as the description gives 200 to "the
    // updated information already exists"; the slug follows the name, the parent is gone, and
    // team edited carries the new permission and names what changed
    assert_eq!(edited["slug"], "core");
    assert!(edited["parent"].is_null());
    assert_eq!(edited["permission"], "admin");
    assert_eq!(edited["notification_setting"], "notifications_disabled");
    expect(alice.get(path).await, 404);
    let events = deliveries(&server).await;
    assert_eq!(names(&events), ["team.edited"]);
    assert_eq!(
        events[0].1["changes"],
        json!({"name": {"from": "Platform Crew"},
               "notification_setting": {"from": "notifications_enabled"}})
    );
    assert_eq!(events[0].1["team"]["permission"], "admin");

    // When alice deletes root, which has a child
    expect(
        alice.call(Method::DELETE, "orgs/acme/teams/root").await,
        204,
    );

    // Then root and child are gone, each with team deleted, and core stays
    expect(alice.get("orgs/acme/teams/child").await, 404);
    expect(alice.get("orgs/acme/teams/core").await, 200);
    let mut deleted: Vec<Value> = deliveries(&server)
        .await
        .iter()
        .map(|(name, payload)| {
            assert_eq!(name, "team.deleted");
            payload["team"]["id"].clone()
        })
        .collect();
    deleted.sort_by_key(Value::to_string);
    assert_eq!(deleted, [json!(ROOT), json!(CHILD)]);
}

#[tokio::test]
async fn a_create_under_the_newer_api_version_takes_no_permission() {
    // Given alice and the API version whose description drops `permission` from the create
    let server = setup().start().await;
    let alice = client(&server, OWNER);
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-github-api-version",
        HeaderValue::from_static("2026-03-10"),
    );

    // When she creates a team with a permission that the older version refuses
    let body = json!({"name": "Newer", "permission": "admin"});
    let created = alice
        .call_json_headers(
            Method::POST,
            "orgs/acme/teams",
            body.to_string().into_bytes(),
            headers,
        )
        .await;

    // Then the team is created with the default permission
    assert_eq!(expect(created, 201).json()["permission"], "pull");
}

#[tokio::test]
async fn a_seeded_slug_is_ascii_and_a_new_team_on_it_in_another_case_is_refused_as_a_team() {
    // Given a seeded team platform under the slug OPS
    let server = setup()
        .entry(json!({"kind": "team", "org": "acme", "name": "Platform", "slug": "OPS"}))
        .start()
        .await;

    // When alice creates a team named Ops, whose slug is ops, and the admin API creates a
    // team under the slug 开发
    let answer = client(&server, OWNER)
        .post("orgs/acme/teams", &json!({"name": "Ops"}))
        .await;
    let other = server
        .admin(
            Method::POST,
            "team",
            Some(&json!({"org": "acme", "name": "Other", "slug": "开发"})),
        )
        .await;

    // Then the name is taken, as slugs match without case, and the admin API refuses a slug
    // that is not ASCII, as it makes an html_url that GitHub's team schema refuses
    let error = &expect(answer, 422).json()["errors"][0];
    assert_eq!(
        (&error["resource"], &error["field"], &error["code"]),
        (&json!("Team"), &json!("data"), &json!("unprocessable"))
    );
    assert_eq!(other.status, StatusCode::UNPROCESSABLE_ENTITY);

    // When alice reads the seeded team by its slug in another case, and the admin API renames
    // root onto the seeded team's name
    let seeded = client(&server, OWNER).get("orgs/acme/teams/Ops").await;
    let renamed = server
        .admin(
            Method::PATCH,
            "team/acme/root",
            Some(&json!({"name": "Platform", "slug": "platform-two"})),
        )
        .await;

    // Then the seed's slug is stored in lowercase, as GitHub stores slugs, and the admin API
    // refuses the name another team has, as the REST update does
    assert_eq!(expect(seeded, 200).json()["slug"], "ops");
    assert_eq!(renamed.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_fork_that_outlives_its_upstream_can_still_leave_a_team() {
    // Given bob's public fork of acme/upstream on crew, and acme/upstream deleted, which makes
    // the fork the root of its network
    let server = setup()
        .entry(json!({
            "kind": "repository", "owner": "acme", "name": "upstream", "visibility": "public",
            "files": {"README.md": "# upstream\n"},
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "fork",
            "fork_of": "acme/upstream", "visibility": "public",
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Forkers",
            "repositories": [{"repository": "bob/fork", "permission": "read"}],
        }))
        .start()
        .await;
    let deleted = server
        .admin(Method::DELETE, "repos/acme/upstream", None)
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{:?}", deleted.body);

    // When alice removes the fork from the team
    let removed = client(&server, OWNER)
        .call(Method::DELETE, "orgs/acme/teams/forkers/repos/bob/fork")
        .await;

    // Then it leaves, as an owner "can remove any repositories from the team"
    expect(removed, 204);
    let repos = expect(
        client(&server, OWNER)
            .get("orgs/acme/teams/forkers/repos")
            .await,
        200,
    );
    assert_eq!(ids(&repos, "full_name"), Vec::<Value>::new());
}

#[tokio::test]
async fn a_team_shows_its_organization_project_settings() {
    // Given acme with repository projects turned off and a Twitter name
    let server = setup().start().await;
    let alice = client(&server, OWNER);
    expect(
        alice
            .call_json(
                Method::PATCH,
                "orgs/acme",
                &json!({"has_repository_projects": false, "twitter_username": "acme"}),
            )
            .await,
        200,
    );

    // When alice reads a team
    let team = expect(alice.get("orgs/acme/teams/crew").await, 200).json();

    // Then its organization carries the settings and profile that GET /orgs/{org} answers
    let organization = &team["organization"];
    assert_eq!(organization["has_organization_projects"], true);
    assert_eq!(organization["has_repository_projects"], false);
    assert_eq!(organization["twitter_username"], "acme");
    assert_eq!(organization["is_verified"], false);
}

#[tokio::test]
async fn an_invitation_through_two_teams_lists_the_same_time_in_both() {
    // Given carol invited to crew, and a minute later to root
    let server = setup().start().await;
    let alice = client(&server, OWNER);
    expect(
        alice
            .call_json(
                Method::PUT,
                "orgs/acme/teams/crew/memberships/carol",
                &json!({}),
            )
            .await,
        200,
    );
    server.clock.advance(60);
    expect(
        alice
            .call_json(
                Method::PUT,
                "orgs/acme/teams/root/memberships/carol",
                &json!({}),
            )
            .await,
        200,
    );

    // When alice lists the invitations of both teams
    let crew = expect(alice.get("orgs/acme/teams/crew/invitations").await, 200).json();
    let root = expect(alice.get("orgs/acme/teams/root/invitations").await, 200).json();

    // Then both name the one organization invitation with one time and two teams
    assert_eq!(crew[0]["id"], root[0]["id"]);
    assert_eq!(crew[0]["created_at"], root[0]["created_at"]);
    assert_eq!(root[0]["team_count"], 2);

    // When alice withdraws carol's crew membership
    expect(
        alice
            .call(Method::DELETE, "orgs/acme/teams/crew/memberships/carol")
            .await,
        204,
    );

    // Then root still shows the invitation as it was sent, with its first time
    let after = expect(alice.get("orgs/acme/teams/root/invitations").await, 200).json();
    assert_eq!(after[0]["created_at"], crew[0]["created_at"]);
    assert_eq!(after[0]["team_count"], 1);
}

#[tokio::test]
async fn a_new_team_is_secret_unless_nested_and_its_creator_maintains_it() {
    // Given bob, a member of acme who maintains child and is a plain member of crew
    let server = setup().start().await;
    let bob = client(&server, BOB);

    // When bob creates a team, a child of child, and a child of crew
    let alone = expect(
        bob.post("orgs/acme/teams", &json!({"name": "Solo"})).await,
        201,
    )
    .json();
    let nested = expect(
        bob.post(
            "orgs/acme/teams",
            &json!({"name": "Nested", "parent_team_slug": "child"}),
        )
        .await,
        201,
    )
    .json();
    let refused = bob
        .post(
            "orgs/acme/teams",
            &json!({"name": "Under Crew", "parent_team_slug": "crew"}),
        )
        .await;

    // Then the first is secret, the child of child closed, and bob maintains both; he may not
    // nest a team under crew, as only a maintainer of the parent team or an owner may, and he
    // may move child, which he maintains, from root, which he does not, under side, which he
    // does, as GitHub asks a maintainer of the child and of the new parent
    assert_eq!(alone["privacy"], "secret");
    assert_eq!(alone["permission"], "pull");
    assert_eq!(alone["description"], "");
    assert_eq!(nested["privacy"], "closed");
    assert_eq!(nested["parent"]["id"], CHILD);
    expect(refused, 403);
    expect(
        bob.post(
            "orgs/acme/teams",
            &json!({"name": "Side", "privacy": "closed"}),
        )
        .await,
        201,
    );
    let moved = bob
        .call_json(
            Method::PATCH,
            "orgs/acme/teams/child",
            &json!({"parent_team_slug": "side"}),
        )
        .await;
    assert_eq!(expect(moved, 201).json()["parent"]["slug"], "side");
    for slug in ["solo", "nested"] {
        let membership = bob
            .get(&format!("orgs/acme/teams/{slug}/memberships/bob"))
            .await;
        assert_eq!(expect(membership, 200).json()["role"], "maintainer");
    }
    deliveries(&server).await;

    // When bob changes only the permission of solo
    let permission = bob
        .call_json(
            Method::PATCH,
            "orgs/acme/teams/solo",
            &json!({"permission": "push"}),
        )
        .await;

    // Then the edit answers 201 and sends team edited with it
    assert_eq!(expect(permission, 201).json()["permission"], "push");
    let events = deliveries(&server).await;
    let edited: Vec<&Value> = events
        .iter()
        .filter(|(name, _)| name == "team.edited")
        .map(|(_, payload)| payload)
        .collect();
    assert_eq!(edited.len(), 1);
    assert_eq!(edited[0]["team"]["permission"], "push");
}

#[tokio::test]
async fn a_team_slug_folds_marks_to_base_letters_and_keeps_underscores() {
    // Given bob, a member of acme
    let server = setup().start().await;
    let bob = client(&server, BOB);

    // When bob names a team with marks, as the description's example, two teams that differ
    // by an underscore and a hyphen, and teams with a comma below, a dotted capital I, a
    // separate combining mark, and a stacked Vietnamese letter written both precomposed and
    // decomposed
    let mut slugs = Vec::new();
    for name in [
        "My TEam Näme",
        "release_managers",
        "release-managers",
        "Echipa Ștefan",
        "İzmir",
        "Na\u{308}me",
        "Việt Nam",
        "Vie\u{323}\u{302}t Team",
    ] {
        let created = bob.post("orgs/acme/teams", &json!({"name": name})).await;
        slugs.push(expect(created, 201).json()["slug"].clone());
    }

    // Then the first slug is the description's my-team-name, an underscore stays, so the two
    // release teams are distinct, and every mark folds into its base letter
    assert_eq!(
        slugs,
        [
            "my-team-name",
            "release_managers",
            "release-managers",
            "echipa-stefan",
            "izmir",
            "name",
            "viet-nam",
            "viet-team",
        ]
    );
}

#[tokio::test]
async fn a_create_with_a_parent_id_ignores_the_parent_slug() {
    // Given acme's owner and root, a closed team
    let server = setup().start().await;

    // When alice creates a team under root by ID, with a parent_team_slug of no team beside it
    let created = client(&server, OWNER)
        .post(
            "orgs/acme/teams",
            &json!({"name": "Crew Two", "parent_team_id": ROOT, "parent_team_slug": "nobody"}),
        )
        .await;

    // Then the slug is ignored, as the description says it is when parent_team_id is given
    assert_eq!(expect(created, 201).json()["parent"]["id"], ROOT);
}

#[tokio::test]
async fn invalid_team_writes_answer_422_and_change_nothing() {
    // Given acme's owner and its teams
    let server = setup().start().await;
    let alice = client(&server, OWNER);

    // When alice sends a create or an update GitHub refuses
    for (method, path, body, field) in [
        (
            Method::POST,
            "orgs/acme/teams",
            json!({"name": "Crew"}),
            "data",
        ),
        (
            Method::POST,
            "orgs/acme/teams",
            json!({"name": "Hidden", "privacy": "secret", "parent_team_id": ROOT}),
            "privacy",
        ),
        (
            Method::POST,
            "orgs/acme/teams",
            json!({"name": "Orphan", "parent_team_id": 1}),
            "parent_team_id",
        ),
        (
            Method::PATCH,
            "orgs/acme/teams/root",
            json!({"parent_team_id": CHILD}),
            "parent_team_id",
        ),
        (
            Method::PATCH,
            "orgs/acme/teams/root",
            json!({"privacy": "secret"}),
            "privacy",
        ),
        (
            Method::POST,
            "orgs/acme/teams",
            json!({"name": "ROOT"}),
            "data",
        ),
    ] {
        let answer = expect(alice.call_json(method, path, &body).await, 422);

        // Then the answer names the field, and no team or webhook comes of it
        assert_eq!(answer.json()["errors"][0]["field"], field, "{body}");
    }
    let teams = expect(alice.get("orgs/acme/teams").await, 200);
    assert_eq!(ids(&teams, "id"), [json!(ROOT), json!(CHILD), json!(CREW)]);
    assert_eq!(names(&deliveries(&server).await), Vec::<&str>::new());
}

#[tokio::test]
async fn team_writes_off_the_request_schema_answer_the_schema_refusal() {
    // Given acme's owner and its teams
    let server = setup().start().await;
    let alice = client(&server, OWNER);

    // When alice sends bodies that the request schemas of the team writes refuse
    for (method, path, body, line) in [
        (
            Method::POST,
            "orgs/acme/teams",
            json!({"name": "Product", "parent_team_id": null}),
            "For 'properties/parent_team_id', nil is not a number.",
        ),
        (
            Method::POST,
            "orgs/acme/teams",
            json!({"name": "Product", "parent_team_id": "123"}),
            "For 'properties/parent_team_id', \"123\" is not a number.",
        ),
        (
            Method::POST,
            "orgs/acme/teams",
            json!({"description": "x"}),
            "\"name\" wasn't supplied.",
        ),
        (
            Method::POST,
            "orgs/acme/teams",
            json!({"name": "Odd", "privacy": "public"}),
            "public is not a member of [\"secret\", \"closed\"].",
        ),
        (
            Method::POST,
            "orgs/acme/teams",
            json!({"name": "Nulls", "repo_names": null}),
            "For 'properties/repo_names', nil is not an array.",
        ),
        (
            Method::POST,
            "orgs/acme/teams",
            json!({"name": "Items", "maintainers": ["bob", 7]}),
            "For 'items', 7 is not a string.",
        ),
        (
            Method::PATCH,
            "orgs/acme/teams/root",
            json!({"description": "new", "permission": null}),
            " is not a member of [\"pull\", \"push\", \"admin\"].\nFor 'properties/permission', nil is not a string.",
        ),
        (
            Method::PUT,
            "orgs/acme/teams/crew/memberships/bob",
            json!({"role": "owner"}),
            "owner is not a member of [\"member\", \"maintainer\"].",
        ),
        (
            Method::PUT,
            "orgs/acme/teams/crew/repos/acme/public",
            json!({"permission": 5}),
            "For 'properties/permission', 5 is not a string.",
        ),
        (
            Method::PUT,
            "orgs/acme/teams/crew/memberships/acme-sso",
            json!({"role": "owner"}),
            "owner is not a member of [\"member\", \"maintainer\"].",
        ),
        (
            Method::PUT,
            "orgs/acme/teams/crew/repos/acme-sso/open",
            json!({"permission": 5}),
            "For 'properties/permission', 5 is not a string.",
        ),
    ] {
        let answer = expect(alice.call_json(method, path, &body).await, 422);

        // Then the answer is GitHub's schema refusal, without field errors, and nothing changes
        let answer = answer.json();
        assert_eq!(
            answer["message"],
            format!("Invalid request.\n\n{line}"),
            "{body}"
        );
        assert_eq!(answer.get("errors"), None, "{body}");
    }
    let teams = expect(alice.get("orgs/acme/teams").await, 200);
    assert_eq!(ids(&teams, "id"), [json!(ROOT), json!(CHILD), json!(CREW)]);
    assert_eq!(names(&deliveries(&server).await), Vec::<&str>::new());
}

#[tokio::test]
async fn only_an_owner_or_a_maintainer_changes_a_team_and_only_an_owner_deletes_a_parent() {
    // Given bob, a plain member of crew and the maintainer of child, under root
    let server = setup().start().await;
    let bob = client(&server, BOB);
    let carol = client(&server, CAROL);
    let rename = json!({"name": "Renamed"});

    // When bob edits crew, adds alice to it, deletes it, edits root, moves child under crew,
    // and creates a team with acme/public, where he is no admin
    let answers = [
        bob.call_json(Method::PATCH, "orgs/acme/teams/crew", &rename)
            .await,
        bob.call_json(
            Method::PUT,
            "orgs/acme/teams/crew/memberships/alice",
            &json!({}),
        )
        .await,
        bob.call(Method::DELETE, "orgs/acme/teams/crew").await,
        bob.call_json(Method::PATCH, "orgs/acme/teams/root", &rename)
            .await,
        bob.call_json(
            Method::PATCH,
            "orgs/acme/teams/child",
            &json!({"parent_team_slug": "crew"}),
        )
        .await,
        bob.call_json(
            Method::PATCH,
            "orgs/acme/teams/child",
            &json!({"parent_team_id": null}),
        )
        .await,
        bob.post(
            "orgs/acme/teams",
            &json!({"name": "Pushers", "permission": "push", "repo_names": ["acme/public"]}),
        )
        .await,
    ];

    // Then each is refused, and no webhook comes of them
    for answer in answers {
        expect(answer, 403);
    }
    assert_eq!(names(&deliveries(&server).await), Vec::<&str>::new());

    // When carol, outside acme, creates a team
    expect(
        carol
            .post("orgs/acme/teams", &json!({"name": "Mine"}))
            .await,
        403,
    );

    // When bob edits child, which he maintains, naming its current parent root, which he does
    // not maintain, and creates a team under child
    expect(
        bob.call_json(
            Method::PATCH,
            "orgs/acme/teams/child",
            &json!({"description": "kept", "parent_team_id": ROOT}),
        )
        .await,
        201,
    );
    expect(
        bob.post(
            "orgs/acme/teams",
            &json!({"name": "Grandchild", "parent_team_id": CHILD}),
        )
        .await,
        201,
    );

    // Then he may not delete child, which now has a child of its own, but alice may
    expect(bob.call(Method::DELETE, "orgs/acme/teams/child").await, 403);
    let alice = client(&server, OWNER);
    expect(
        alice.call(Method::DELETE, "orgs/acme/teams/child").await,
        204,
    );
    expect(alice.get("orgs/acme/teams/grandchild").await, 404);
}

#[tokio::test]
async fn team_memberships_add_change_and_remove_members_through_one_path() {
    // Given acme's owner alice and crew, with bob as a member
    let server = setup().start().await;
    let alice = client(&server, OWNER);
    let path = "orgs/acme/teams/crew/memberships/bob";

    // When alice makes bob a maintainer, then removes him, as go-github v93 github/teams.go
    // AddTeamMembershipBySlug and RemoveTeamMembershipBySlug send it
    let changed = expect(
        alice
            .call_json(Method::PUT, path, &json!({"role": "maintainer"}))
            .await,
        200,
    )
    .json();
    expect(alice.call(Method::DELETE, path).await, 204);
    let added = expect(alice.call_json(Method::PUT, path, &json!({})).await, 200).json();

    // Then the role changed without a webhook, and the removal and the new membership send one
    assert_eq!(changed["role"], "maintainer");
    assert_eq!(changed["state"], "active");
    assert_eq!(added["role"], "member");
    let events = deliveries(&server).await;
    assert_eq!(names(&events), ["membership.removed", "membership.added"]);
    assert_eq!(events[0].1["team"]["id"], CREW);

    // When alice adds an organization, or sends an unknown role
    let org = alice
        .call_json(
            Method::PUT,
            "orgs/acme/teams/crew/memberships/acme-sso",
            &json!({}),
        )
        .await;
    let role = alice
        .call_json(Method::PUT, path, &json!({"role": "owner"}))
        .await;
    let null = alice
        .call_json(Method::PUT, path, &json!({"role": null}))
        .await;

    // Then each is refused, a null role too, as the description gives role no null
    expect(org, 422);
    expect(role, 422);
    expect(null, 422);
}

#[tokio::test]
async fn a_user_outside_the_org_gets_a_pending_team_membership_until_the_invitation_is_accepted() {
    // Given carol, outside acme, and bob, who maintains child but does not own acme
    let server = setup().start().await;
    let alice = client(&server, OWNER);
    let carol = client(&server, CAROL);
    let bob = client(&server, BOB);

    // When bob adds carol to child, and alice adds her to crew as a maintainer
    let refused = bob
        .call_json(
            Method::PUT,
            "orgs/acme/teams/child/memberships/carol",
            &json!({}),
        )
        .await;
    let pending = alice
        .call_json(
            Method::PUT,
            "orgs/acme/teams/crew/memberships/carol",
            &json!({"role": "maintainer"}),
        )
        .await;

    // Then only alice may, and carol's membership waits for her as an org invitation
    expect(refused, 403);
    assert_eq!(expect(pending, 200).json()["state"], "pending");
    let membership = alice.get("orgs/acme/teams/crew/memberships/carol").await;
    assert_eq!(expect(membership, 200).json()["state"], "pending");
    let invitations = expect(alice.get("orgs/acme/teams/crew/invitations").await, 200);
    assert_eq!(ids(&invitations, "login"), [json!("carol")]);
    assert_eq!(invitations.json()[0]["team_count"], 1);
    let members = expect(alice.get("orgs/acme/teams/crew/members").await, 200);
    assert_eq!(ids(&members, "login"), [json!("bob")]);
    expect(bob.get("orgs/acme/teams/crew/invitations").await, 403);
    let events = deliveries(&server).await;
    assert_eq!(names(&events), ["organization.member_invited"]);
    assert_eq!(events[0].1["invitation"]["team_count"], 1);

    // When carol accepts the org invitation
    expect(
        carol
            .call_json(
                Method::PATCH,
                "user/memberships/orgs/acme",
                &json!({"state": "active"}),
            )
            .await,
        200,
    );

    // Then she is an active maintainer of crew and the invitation list is empty
    let membership = alice.get("orgs/acme/teams/crew/memberships/carol").await;
    let membership = expect(membership, 200).json();
    assert_eq!(membership["state"], "active");
    assert_eq!(membership["role"], "maintainer");
    let invitations = expect(alice.get("orgs/acme/teams/crew/invitations").await, 200);
    assert_eq!(ids(&invitations, "login"), Vec::<Value>::new());
    let events = deliveries(&server).await;
    assert_eq!(
        names(&events),
        ["organization.member_added", "membership.added"]
    );
    assert_eq!(events[1].1["member"]["id"], fixture::CAROL_ID);
}

#[tokio::test]
async fn a_withdrawn_pending_team_membership_leaves_the_org_invitation() {
    // Given carol's pending membership of crew
    let server = setup().start().await;
    let alice = client(&server, OWNER);
    let path = "orgs/acme/teams/crew/memberships/carol";
    expect(alice.call_json(Method::PUT, path, &json!({})).await, 200);

    // When alice removes it
    expect(alice.call(Method::DELETE, path).await, 204);

    // Then the team has no membership or invitation for carol, and acme still invites her
    expect(alice.get(path).await, 404);
    let invitations = expect(alice.get("orgs/acme/teams/crew/invitations").await, 200);
    assert_eq!(ids(&invitations, "login"), Vec::<Value>::new());
    let org = expect(alice.get("orgs/acme/memberships/carol").await, 200);
    assert_eq!(org.json()["state"], "pending");

    // When alice adds carol again, and the admin API removes her from crew
    expect(alice.call_json(Method::PUT, path, &json!({})).await, 200);
    let removed = server
        .admin(Method::DELETE, "team/acme/crew/members/carol", None)
        .await;

    // Then the admin removal withdraws the pending membership too
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    expect(alice.get(path).await, 404);
}

#[tokio::test]
async fn team_lists_show_child_teams_and_inherited_members_and_repositories() {
    // Given root with child, whose maintainer is bob, both teams on acme/public, bob's public
    // fork of acme/public, and one open issue on it
    let server = setup()
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "public-fork",
            "fork_of": "acme/public", "visibility": "public",
        }))
        .start()
        .await;
    let bob = client(&server, BOB);
    expect(
        client(&server, OWNER)
            .post("repos/acme/public/issues", &json!({"title": "Open one"}))
            .await,
        201,
    );

    // When bob lists root's child teams, members, maintainers and repositories
    let children = expect(bob.get("orgs/acme/teams/root/teams").await, 200);
    let members = expect(bob.get("orgs/acme/teams/root/members").await, 200);
    let maintainers = expect(
        bob.get("orgs/acme/teams/child/members?role=maintainer")
            .await,
        200,
    );
    let none = expect(
        bob.get("orgs/acme/teams/root/members?role=maintainer")
            .await,
        200,
    );
    let repos = expect(bob.get("orgs/acme/teams/child/repos").await, 200);

    // Then child is listed, bob is a member of root only through child, and child reaches
    // acme/public with the higher role of root
    assert_eq!(ids(&children, "id"), [json!(CHILD)]);
    assert_eq!(children.json()[0]["parent"]["id"], ROOT);
    let member = &members.json()[0];
    assert_eq!(member["login"], "bob");
    assert_eq!(member["role"], "member");
    assert_eq!(member["inherited"], true);
    assert_eq!(maintainers.json()[0]["inherited"], false);
    assert_eq!(ids(&none, "login"), Vec::<Value>::new());
    let repo = &repos.json()[0];
    assert_eq!(repo["id"], fixture::PUBLIC_REPO_ID);
    assert_eq!(repo["role_name"], "maintain");
    assert_eq!(repo["permissions"]["maintain"], true);
    assert_eq!(repo["forks_count"], 1);
    assert_eq!(repo["open_issues_count"], 1);
}

#[tokio::test]
async fn the_teams_of_the_authenticated_user_include_parent_teams_and_skip_orgs_behind_sso() {
    // Given bob in child and crew, and alice in a team of the SSO-enforced acme-sso
    let server = setup().start().await;

    // When each lists their teams, as go-github v93 github/teams.go ListUserTeams sends it
    let bobs = expect(client(&server, BOB).get("user/teams").await, 200);
    let alices = expect(client(&server, OWNER).get("user/teams").await, 200);

    // Then bob gets root through child, by ID, and alice gets none and the SSO header
    assert_eq!(ids(&bobs, "id"), [json!(ROOT), json!(CHILD), json!(CREW)]);
    assert_eq!(bobs.json()[0]["organization"]["login"], "acme");
    assert_eq!(ids(&alices, "id"), Vec::<Value>::new());
    assert_eq!(
        alices.header("x-github-sso"),
        format!("partial-results; organizations={}", fixture::SSO_ORG_ID)
    );

    // When bob reads his teams again with the tag of the first answer
    let mut tagged = HeaderMap::new();
    let tag = HeaderValue::from_str(bobs.header("etag"))
        .unwrap_or_else(|e| panic!("the tag of user/teams: {e}"));
    tagged.insert(http::header::IF_NONE_MATCH, tag);
    let again = client(&server, BOB)
        .call_headers(Method::GET, "user/teams", tagged)
        .await;

    // Then the unchanged list is not sent again, as the description's 304 says
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);
    assert_eq!(again.body.len(), 0);
}

#[tokio::test]
async fn a_team_of_an_organization_without_a_name_leaves_the_name_out() {
    // Given beta, an organization without a display name, where alice is an owner
    let server = setup()
        .entry(json!({"kind": "org", "login": "beta", "members": [{"login": "alice", "role": "admin"}]}))
        .start()
        .await;

    // When alice creates a team in beta
    let created = client(&server, OWNER)
        .post("orgs/beta/teams", &json!({"name": "Ops"}))
        .await;

    // Then the team's organization has no name, which GitHub's team-organization schema
    // leaves out rather than null
    let created = expect(created, 201).json();
    assert_eq!(created["organization"]["login"], "beta");
    assert!(created["organization"].get("name").is_none());
}

#[tokio::test]
async fn team_removals_keep_the_forks_of_members_who_had_no_access_to_lose() {
    for path in [
        "orgs/acme/teams/far/repos/acme/private",
        "orgs/acme/teams/far",
        "orgs/acme/teams/deep/memberships/bob",
    ] {
        // Given bob's private fork of acme/private, and far, which gives acme/private from
        // above a chain of 32 teams that ends in deep, whose member bob is, so bob's access
        // stops short of far's grant
        let mut builder = setup()
            .entry(json!({
                "kind": "repository", "owner": "bob", "name": "private-fork",
                "fork_of": "acme/private", "visibility": "private",
            }))
            .entry(json!({
                "kind": "team", "org": "acme", "name": "Far",
                "repositories": [{"repository": "acme/private", "permission": "read"}],
            }));
        let mut parent = String::from("far");
        for level in 1..=32 {
            let name = format!("level-{level}");
            builder = builder.entry(json!({
                "kind": "team", "org": "acme", "name": name, "parent": parent,
            }));
            parent = name;
        }
        let server = builder
            .entry(json!({
                "kind": "team", "org": "acme", "name": "Deep", "parent": parent,
                "members": [{"login": "bob"}],
            }))
            .start()
            .await;
        let bob = client(&server, BOB);
        expect(bob.get("repos/acme/private").await, 404);

        // When alice removes acme/private from far, deletes far, or removes bob from deep
        let removed = client(&server, OWNER).call(Method::DELETE, path).await;

        // Then bob's fork stays, as none of them took access away from him
        expect(removed, 204);
        expect(bob.get("repos/bob/private-fork").await, 200);
    }
}

#[tokio::test]
async fn repository_writes_need_admin_on_the_repository_and_send_team_webhooks() {
    // Given crew without a repository and with the seeded permission push, alice, an admin of
    // acme's repositories, and bob, a member who maintains child
    let server = setup().start().await;
    let alice = client(&server, OWNER);
    let bob = client(&server, BOB);
    let path = "orgs/acme/teams/crew/repos/acme/private";

    // When bob adds acme/public, which he maintains through root, to crew, and alice adds
    // acme/private, changes it and removes it
    let refused = bob
        .call_json(
            Method::PUT,
            "orgs/acme/teams/crew/repos/acme/public",
            &json!({"permission": "push"}),
        )
        .await;
    expect(alice.call_json(Method::PUT, path, &json!({})).await, 204);
    let read = expect(alice.get("orgs/acme/teams/crew/repos").await, 200);
    expect(
        alice
            .call_json(Method::PUT, path, &json!({"permission": "admin"}))
            .await,
        204,
    );
    expect(alice.call(Method::DELETE, path).await, 204);

    // Then bob is refused, the team's permission gives write, and each change sends its webhook
    expect(refused, 403);
    assert_eq!(read.json()[0]["role_name"], "write");
    let events = deliveries(&server).await;
    assert_eq!(
        names(&events),
        [
            "team.added_to_repository",
            "team_add",
            "team.edited",
            "team.removed_from_repository"
        ]
    );
    assert_eq!(
        events[2].1["changes"]["repository"]["permissions"]["from"],
        json!({"pull": true, "push": true, "admin": false})
    );
    assert_eq!(events[3].1["repository"]["id"], fixture::PRIVATE_REPO_ID);

    // When alice names a repository that does not exist, or an unknown permission
    let unseen = "orgs/acme/teams/crew/repos/acme/absent";
    let absent = [
        alice.call_json(Method::PUT, unseen, &json!({})).await,
        alice.call(Method::DELETE, unseen).await,
    ];
    let unknown = alice
        .call_json(Method::PUT, path, &json!({"permission": "owner"}))
        .await;

    // Then GitHub answers 404 for the repository and 422 for the permission
    for answer in absent {
        expect(answer, 404);
    }
    expect(unknown, 422);

    // When alice, with a classic token that holds only public_repo, adds the public acme/public
    let public = client(&server, PUBLIC_REPO);
    expect(
        public
            .call_json(
                Method::PUT,
                "orgs/acme/teams/crew/repos/acme/public",
                &json!({}),
            )
            .await,
        204,
    );
    assert_eq!(
        names(&deliveries(&server).await),
        ["team.added_to_repository", "team_add"]
    );

    // When bob removes acme/public from child, which he maintains without admin on it
    expect(
        bob.call(Method::DELETE, "orgs/acme/teams/child/repos/acme/public")
            .await,
        204,
    );

    // Then the repository leaves child, as "a team maintainer ... can remove any repositories
    // from the team"
    let events = deliveries(&server).await;
    assert_eq!(names(&events), ["team.removed_from_repository"]);
    assert_eq!(events[0].1["team"]["id"], CHILD);
}

#[tokio::test]
async fn a_team_repository_write_needs_the_sso_of_the_team_organization() {
    // Given alice, an owner of acme-sso without SSO, its team guarded and its public repository
    let server = setup().start().await;
    let alice = client(&server, OWNER);

    // When alice adds acme-sso/open to guarded and removes it, and does the same with a team
    // slug that names no team
    let path = "orgs/acme-sso/teams/guarded/repos/acme-sso/open";
    let missing = "orgs/acme-sso/teams/missing/repos/acme-sso/open";
    let answers = [
        alice.call_json(Method::PUT, path, &json!({})).await,
        alice.call(Method::DELETE, path).await,
        alice.call_json(Method::PUT, missing, &json!({})).await,
        alice.call(Method::DELETE, missing).await,
    ];

    // Then all need SSO, as the organization's resources do, before the team is looked up,
    // so the answer tells nothing of which team slugs exist
    for answer in answers {
        let answer = expect(answer, 403);
        assert!(answer.header("x-github-sso").starts_with("required; url="));
    }
}

#[tokio::test]
async fn removing_a_team_repository_deletes_the_private_forks_of_members_who_lose_access() {
    // Given bob, who reaches acme/private only through readers, his private fork of it, and
    // his private fork of acme/vault, another private repository that no team of his reaches
    let server = setup()
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Readers",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "acme", "name": "vault", "visibility": "private",
            "files": {"README.md": "# vault\n"},
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "private-fork",
            "fork_of": "acme/private", "visibility": "private",
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "vault-fork",
            "fork_of": "acme/vault", "visibility": "private",
        }))
        .entry(json!({
            "kind": "user", "login": "dave", "tokens": [{"token": DAVE}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "dave", "name": "private-fork",
            "fork_of": "acme/private", "visibility": "private",
        }))
        .start()
        .await;
    let alice = client(&server, OWNER);
    let bob = client(&server, BOB);
    let dave = client(&server, DAVE);
    expect(bob.get("repos/bob/private-fork").await, 200);

    // When alice removes acme/private from readers
    expect(
        alice
            .call(Method::DELETE, "orgs/acme/teams/readers/repos/acme/private")
            .await,
        204,
    );

    // Then bob's fork of acme/private is gone, as GitHub deletes the private forks of a user
    // who loses access; his fork of acme/vault, whose access did not change, stays, and so
    // does the fork of dave, who never reached acme/private through readers
    expect(bob.get("repos/bob/private-fork").await, 404);
    expect(bob.get("repos/bob/vault-fork").await, 200);
    expect(dave.get("repos/dave/private-fork").await, 200);
}

#[tokio::test]
async fn a_team_create_with_repositories_needs_a_repository_scope_on_a_classic_token() {
    // Given alice, an owner and admin of acme's repositories, with a classic token that holds
    // admin:org and no repository scope
    let server = setup().start().await;
    let alice = client(&server, ORG_ONLY);

    // When she creates a team with acme/public, and one without a repository
    let with_repo = alice
        .post(
            "orgs/acme/teams",
            &json!({"name": "Writers", "repo_names": ["acme/public"]}),
        )
        .await;
    let without = alice
        .post("orgs/acme/teams", &json!({"name": "Plain"}))
        .await;

    // Then the first is refused, as a repository write needs repo or public_repo, and the
    // second needs only admin:org
    let with_repo = expect(with_repo, 403);
    assert_eq!(
        with_repo.header("x-accepted-oauth-scopes"),
        "public_repo, repo"
    );
    expect(without, 201);

    // When she removes acme/public from root, which she manages as an owner
    let removed = alice
        .call(Method::DELETE, "orgs/acme/teams/root/repos/acme/public")
        .await;

    // Then the repository write needs the repository scope too, and the scopes it names are
    // only those that reach it, without admin:org
    assert_eq!(
        expect(removed, 403).header("x-accepted-oauth-scopes"),
        "public_repo, repo"
    );
}

#[tokio::test]
async fn the_teams_of_a_user_token_of_an_app_without_members_access_are_listed() {
    // Given an App on acme that holds only metadata read, and bob's user token of it
    let server = setup()
        .entry(json!({
            "kind": "app", "id": 4301, "slug": "plain", "owner": "acme",
            "public_key": fixture::APP_PUBLIC_KEY, "events": [],
            "permissions": {"metadata": "read"},
        }))
        .entry(json!({
            "kind": "installation", "id": 5301, "app": "plain", "account": "acme",
            "repository_selection": "all", "permissions": {"metadata": "read"},
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "开发", "slug": "dev",
            "members": [{"login": "bob"}],
        }))
        .start()
        .await;
    user_token(&server, BOB_APP, fixture::BOB_ID, 4301);

    // When bob lists his teams with it
    let teams = expect(client(&server, BOB_APP).get("user/teams").await, 200);

    // Then his acme teams are there, as GitHub asks no permission for this list, among them the
    // seeded team named in another script under the slug the seed gives it
    let slugs = ids(&teams, "slug");
    assert_eq!(
        slugs,
        [json!("root"), json!("child"), json!("crew"), json!("dev")]
    );
    assert_eq!(teams.json()[3]["name"], "开发");
    assert_eq!(teams.json()[1]["parent"]["id"], ROOT);
}

#[tokio::test]
async fn deleting_a_parent_team_deletes_only_the_forks_of_members_of_the_child_that_gave_access() {
    // Given hub with two children: one gives bob acme/private, the other holds only dave;
    // both own a private fork of acme/private
    let server = setup()
        .entry(json!({
            "kind": "user", "login": "dave", "tokens": [{"token": DAVE}],
        }))
        .entry(json!({"kind": "org_membership", "org": "acme", "login": "dave"}))
        .entry(json!({"kind": "team", "org": "acme", "name": "Hub"}))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Readers", "parent": "hub",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Others", "parent": "hub",
            "members": [{"login": "dave"}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "private-fork",
            "fork_of": "acme/private", "visibility": "private",
        }))
        .entry(json!({
            "kind": "repository", "owner": "dave", "name": "private-fork",
            "fork_of": "acme/private", "visibility": "private",
        }))
        .start()
        .await;

    // When alice deletes hub
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/hub")
            .await,
        204,
    );

    // Then bob, who lost acme/private, loses his fork, and dave, who never had it, keeps his
    expect(
        client(&server, BOB).get("repos/bob/private-fork").await,
        404,
    );
    expect(
        client(&server, DAVE).get("repos/dave/private-fork").await,
        200,
    );
}

#[tokio::test]
async fn a_fork_whose_parent_grant_goes_with_its_parent_fork_goes_too() {
    // Given readers, which gives bob and dave acme/private, holders, which gives dave bob's
    // private fork of it, and dave's private fork of bob's fork
    let mut seed = setup();
    for entry in [
        json!({"kind": "user", "login": "dave", "tokens": [{"token": DAVE}]}),
        json!({"kind": "org_membership", "org": "acme", "login": "dave"}),
        json!({
            "kind": "repository", "owner": "bob", "name": "private-fork",
            "fork_of": "acme/private", "visibility": "private",
        }),
        json!({
            "kind": "repository", "owner": "dave", "name": "copy",
            "fork_of": "bob/private-fork", "visibility": "private",
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Readers",
            "members": [{"login": "bob"}, {"login": "dave"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Holders",
            "members": [{"login": "dave"}],
            "repositories": [{"repository": "bob/private-fork", "permission": "read"}],
        }),
    ] {
        seed = seed.entry(entry);
    }
    let server = seed.start().await;
    let dave = client(&server, DAVE);
    expect(dave.get("repos/dave/copy").await, 200);

    // When alice removes acme/private from readers
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/readers/repos/acme/private")
            .await,
        204,
    );

    // Then bob's fork goes, holders' grant on it goes with it, and dave's fork, which moves up
    // to acme/private that dave no longer reaches, goes too
    expect(
        client(&server, BOB).get("repos/bob/private-fork").await,
        404,
    );
    expect(dave.get("repos/dave/copy").await, 404);
}

#[tokio::test]
async fn deleting_a_parent_team_judges_each_child_team_by_its_own_members() {
    // Given hub with two children: readers gives dave acme/private, and holders gives bob
    // other's private direct fork of it; dave owns a private fork of other's fork, which he
    // reaches through readers' grant on acme/private and never through holders
    let mut seed = setup();
    for entry in [
        json!({"kind": "user", "login": "dave", "tokens": [{"token": DAVE}]}),
        json!({"kind": "org_membership", "org": "acme", "login": "dave"}),
        json!({"kind": "org", "login": "other", "members": [{"login": "alice", "role": "admin"}]}),
        json!({
            "kind": "repository", "owner": "other", "name": "fork",
            "fork_of": "acme/private", "visibility": "private",
        }),
        json!({
            "kind": "repository", "owner": "dave", "name": "copy",
            "fork_of": "other/fork", "visibility": "private",
        }),
        json!({"kind": "team", "org": "acme", "name": "Hub"}),
        json!({
            "kind": "team", "org": "acme", "name": "Readers", "parent": "hub",
            "members": [{"login": "dave"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Holders", "parent": "hub",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "other/fork", "permission": "read"}],
        }),
    ] {
        seed = seed.entry(entry);
    }
    let server = seed.start().await;
    let dave = client(&server, DAVE);
    expect(dave.get("repos/dave/copy").await, 200);

    // When alice deletes hub
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/hub")
            .await,
        204,
    );

    // Then dave's copy stays: readers' grant on acme/private ends at other's fork, which
    // another organization owns, and holders' grant on that fork was never dave's
    expect(dave.get("repos/dave/copy").await, 200);
}

#[tokio::test]
async fn a_fork_of_a_deleted_fork_goes_when_its_owner_had_access_only_through_that_fork() {
    // Given readers, which gives bob acme/private, holders, which gives dave, who is not in
    // readers, only bob's private fork of it, and dave's private fork of bob's fork
    let mut seed = setup();
    for entry in [
        json!({"kind": "user", "login": "dave", "tokens": [{"token": DAVE}]}),
        json!({"kind": "org_membership", "org": "acme", "login": "dave"}),
        json!({
            "kind": "repository", "owner": "bob", "name": "private-fork",
            "fork_of": "acme/private", "visibility": "private",
        }),
        json!({
            "kind": "repository", "owner": "dave", "name": "copy",
            "fork_of": "bob/private-fork", "visibility": "private",
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Readers",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Holders",
            "members": [{"login": "dave"}],
            "repositories": [{"repository": "bob/private-fork", "permission": "read"}],
        }),
    ] {
        seed = seed.entry(entry);
    }
    let server = seed.start().await;
    let dave = client(&server, DAVE);
    expect(dave.get("repos/dave/copy").await, 200);

    // When alice removes acme/private from readers
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/readers/repos/acme/private")
            .await,
        204,
    );

    // Then bob's fork goes, holders' grant on it with it, and dave's fork, which moved up to
    // acme/private that dave never reached, goes too
    expect(
        client(&server, BOB).get("repos/bob/private-fork").await,
        404,
    );
    expect(dave.get("repos/dave/copy").await, 404);
}

#[tokio::test]
async fn a_fork_below_a_surviving_fork_goes_when_its_grant_went_with_a_deleted_fork() {
    // Given the chain acme/private, bob's fork of it (readers gives bob acme/private), dave's
    // fork of bob's (others gives dave acme/private), and carol's fork of dave's, which carol
    // reaches only through holders' grant on bob's fork, which dave's fork inherits
    let mut seed = setup();
    for entry in [
        json!({"kind": "user", "login": "dave", "tokens": [{"token": DAVE}]}),
        json!({"kind": "org_membership", "org": "acme", "login": "dave"}),
        json!({"kind": "org_membership", "org": "acme", "login": "carol"}),
        json!({
            "kind": "repository", "owner": "bob", "name": "f",
            "fork_of": "acme/private", "visibility": "private",
        }),
        json!({
            "kind": "repository", "owner": "dave", "name": "g",
            "fork_of": "bob/f", "visibility": "private",
        }),
        json!({
            "kind": "repository", "owner": "carol", "name": "h",
            "fork_of": "dave/g", "visibility": "private",
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Readers",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Others",
            "members": [{"login": "dave"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Holders",
            "members": [{"login": "carol"}],
            "repositories": [{"repository": "bob/f", "permission": "read"}],
        }),
    ] {
        seed = seed.entry(entry);
    }
    let server = seed.start().await;
    let carol = client(&server, CAROL);
    expect(carol.get("repos/carol/h").await, 200);

    // When alice removes acme/private from readers
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/readers/repos/acme/private")
            .await,
        204,
    );

    // Then bob's fork goes and holders' grant with it; dave's fork stays, as others still
    // gives dave acme/private, and carol's fork of it goes, as carol reached it only through
    // the grant on bob's fork
    expect(client(&server, BOB).get("repos/bob/f").await, 404);
    expect(client(&server, DAVE).get("repos/dave/g").await, 200);
    expect(carol.get("repos/carol/h").await, 404);
}

#[tokio::test]
async fn the_fork_cleanup_passes_through_a_fork_of_the_teams_own_organization() {
    // Given acme/private, bob's fork of it (readers gives bob acme/private), acme's own fork
    // bridge of bob's fork, and dave's fork of acme/bridge, which dave reaches only through
    // holders' grant on bob's fork, which acme/bridge inherits
    let mut seed = setup();
    for entry in [
        json!({"kind": "user", "login": "dave", "tokens": [{"token": DAVE}]}),
        json!({"kind": "org_membership", "org": "acme", "login": "dave"}),
        json!({
            "kind": "repository", "owner": "bob", "name": "f",
            "fork_of": "acme/private", "visibility": "private",
        }),
        json!({
            "kind": "repository", "owner": "acme", "name": "bridge",
            "fork_of": "bob/f", "visibility": "private",
        }),
        json!({
            "kind": "repository", "owner": "dave", "name": "work",
            "fork_of": "acme/bridge", "visibility": "private",
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Readers",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Holders",
            "members": [{"login": "dave"}],
            "repositories": [{"repository": "bob/f", "permission": "read"}],
        }),
    ] {
        seed = seed.entry(entry);
    }
    let server = seed.start().await;
    let dave = client(&server, DAVE);
    expect(dave.get("repos/dave/work").await, 200);

    // When alice removes acme/private from readers
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/readers/repos/acme/private")
            .await,
        204,
    );

    // Then bob's fork goes with holders' grant on it, and dave's fork below acme's own fork
    // goes too, as only another organization's fork shields the forks below it
    expect(client(&server, BOB).get("repos/bob/f").await, 404);
    expect(dave.get("repos/dave/work").await, 404);
}

#[tokio::test]
async fn an_org_member_removal_keeps_the_forks_of_others_below_the_members_fork() {
    // Given readers, bob's only way to acme/private, bob's private fork of it, and dave's
    // private fork of bob's fork, which dave reaches only through holders' grant on bob's fork
    let mut seed = setup();
    for entry in [
        json!({"kind": "user", "login": "dave", "tokens": [{"token": DAVE}]}),
        json!({"kind": "org_membership", "org": "acme", "login": "dave"}),
        json!({
            "kind": "repository", "owner": "bob", "name": "f",
            "fork_of": "acme/private", "visibility": "private",
        }),
        json!({
            "kind": "repository", "owner": "dave", "name": "copy",
            "fork_of": "bob/f", "visibility": "private",
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Readers",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Holders",
            "members": [{"login": "dave"}],
            "repositories": [{"repository": "bob/f", "permission": "read"}],
        }),
    ] {
        seed = seed.entry(entry);
    }
    let server = seed.start().await;

    // When alice removes bob from acme
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/members/bob")
            .await,
        204,
    );

    // Then bob's fork goes, and dave's fork of it stays, as the removal of an organization
    // member keeps the forks that other accounts made of the member's forks
    expect(client(&server, BOB).get("repos/bob/f").await, 404);
    let copy = expect(client(&server, DAVE).get("repos/dave/copy").await, 200).json();
    assert_eq!(copy["fork"], true);
}

#[tokio::test]
async fn a_bot_member_of_the_organization_joins_a_team_through_rest() {
    // Given robot[bot], a bot account and a member of acme
    let server = setup()
        .entry(json!({"kind": "user", "login": "robot[bot]", "type": "Bot"}))
        .entry(json!({"kind": "org_membership", "org": "acme", "login": "robot[bot]"}))
        .start()
        .await;

    // When alice makes robot[bot] a maintainer of crew
    let joined = client(&server, OWNER)
        .call_json(
            Method::PUT,
            "orgs/acme/teams/crew/memberships/robot%5Bbot%5D",
            &json!({"role": "maintainer"}),
        )
        .await;

    // Then robot[bot] joins, as the description answers 422 only for an organization
    assert_eq!(expect(joined, 200).json()["role"], "maintainer");
}

#[tokio::test]
async fn a_bot_outside_the_organization_is_refused_a_team_membership() {
    // Given outsider[bot], a bot account that is not a member of acme
    let server = setup()
        .entry(json!({"kind": "user", "login": "outsider[bot]", "type": "Bot"}))
        .start()
        .await;

    // When alice adds outsider[bot] to crew, and the admin API adds it too
    let refused = client(&server, OWNER)
        .call_json(
            Method::PUT,
            "orgs/acme/teams/crew/memberships/outsider%5Bbot%5D",
            &json!({}),
        )
        .await;
    let admin = server
        .admin(
            Method::PUT,
            "team/acme/crew/members/outsider%5Bbot%5D",
            Some(&json!({})),
        )
        .await;

    // Then both adds are refused, as the organization invitation they would need invites
    // users only, and no invitation or webhook comes of them
    let error = &expect(refused, 422).json()["errors"][0];
    assert_eq!(
        (&error["resource"], &error["field"]),
        (&json!("TeamMember"), &json!("user"))
    );
    assert_eq!(admin.status.as_u16(), 422, "{:?}", admin.body);
    let pending = client(&server, OWNER)
        .get("orgs/acme/teams/crew/invitations")
        .await;
    assert_eq!(expect(pending, 200).json(), json!([]));
    assert_eq!(names(&deliveries(&server).await), Vec::<&str>::new());
}

#[tokio::test]
async fn an_owner_keeps_a_fork_of_a_fork_after_leaving_the_team_that_gave_the_upstream() {
    // Given core, which gives alice, an owner of acme, and bob acme/private, bob's private
    // fork of it, and alice's private fork of bob's fork
    let mut seed = setup();
    for entry in [
        json!({
            "kind": "repository", "owner": "bob", "name": "f",
            "fork_of": "acme/private", "visibility": "private",
        }),
        json!({
            "kind": "repository", "owner": "alice", "name": "g",
            "fork_of": "bob/f", "visibility": "private",
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Core",
            "members": [{"login": "alice"}, {"login": "bob"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }),
    ] {
        seed = seed.entry(entry);
    }
    let server = seed.start().await;
    let alice = client(&server, OWNER);
    expect(alice.get("repos/alice/g").await, 200);

    // When alice leaves core
    expect(
        alice
            .call(Method::DELETE, "orgs/acme/teams/core/memberships/alice")
            .await,
        204,
    );

    // Then alice keeps her fork, as an owner of acme reaches every fork in its network
    expect(alice.get("repos/alice/g").await, 200);
}

#[tokio::test]
async fn a_member_keeps_a_fork_of_a_fork_of_an_internal_repository_after_leaving_the_team() {
    // Given acme/inner, an internal repository, bob's private fork of it, and dave's private
    // fork of bob's fork, where dave, a member of acme, is in core, which gives acme/inner
    let mut seed = setup();
    for entry in [
        json!({"kind": "user", "login": "dave", "tokens": [{"token": DAVE}]}),
        json!({"kind": "org_membership", "org": "acme", "login": "dave"}),
        json!({
            "kind": "repository", "owner": "acme", "name": "inner", "visibility": "internal",
            "files": {"README.md": "# inner\n"},
        }),
        json!({
            "kind": "repository", "owner": "bob", "name": "f",
            "fork_of": "acme/inner", "visibility": "private",
        }),
        json!({
            "kind": "repository", "owner": "dave", "name": "g",
            "fork_of": "bob/f", "visibility": "private",
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Core",
            "members": [{"login": "dave"}],
            "repositories": [{"repository": "acme/inner", "permission": "read"}],
        }),
    ] {
        seed = seed.entry(entry);
    }
    let server = seed.start().await;
    let dave = client(&server, DAVE);
    expect(dave.get("repos/dave/g").await, 200);

    // When an owner takes dave out of core
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/core/memberships/dave")
            .await,
        204,
    );

    // Then dave keeps his fork, as every member of acme still reads acme/inner
    expect(dave.get("repos/dave/g").await, 200);
}

#[tokio::test]
async fn deleting_a_parent_team_deletes_a_fork_of_a_fork_whose_grant_it_ended() {
    // Given hub with two children: readers gives bob acme/private, holders gives dave only
    // bob's private fork of it, and dave owns a private fork of bob's fork
    let server = setup()
        .entry(json!({
            "kind": "user", "login": "dave", "tokens": [{"token": DAVE}],
        }))
        .entry(json!({"kind": "org_membership", "org": "acme", "login": "dave"}))
        .entry(json!({"kind": "team", "org": "acme", "name": "Hub"}))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Readers", "parent": "hub",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "private-fork",
            "fork_of": "acme/private", "visibility": "private",
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Holders", "parent": "hub",
            "members": [{"login": "dave"}],
            "repositories": [{"repository": "bob/private-fork", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "dave", "name": "deeper-fork",
            "fork_of": "bob/private-fork", "visibility": "private",
        }))
        .start()
        .await;
    let dave = client(&server, DAVE);
    expect(dave.get("repos/dave/deeper-fork").await, 200);

    // When alice deletes hub, which ends both grants at once
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/hub")
            .await,
        204,
    );

    // Then bob's fork goes, and so does dave's, as dave lost the only grant on the fork his
    // came from, though bob's went first and dave's moved up to acme/private
    expect(
        client(&server, BOB).get("repos/bob/private-fork").await,
        404,
    );
    expect(dave.get("repos/dave/deeper-fork").await, 404);
}

#[tokio::test]
async fn removing_a_fork_from_a_team_keeps_a_fork_of_it_whose_owner_reaches_its_upstream() {
    // Given readers, which gives bob acme/private, holders, which gives bob other's private
    // direct fork of it, and bob's private fork of other's fork
    let server = setup()
        .entry(json!({
            "kind": "org", "login": "other", "members": [{"login": "alice", "role": "admin"}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "other", "name": "fork",
            "fork_of": "acme/private", "visibility": "private",
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "copy",
            "fork_of": "other/fork", "visibility": "private",
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Readers",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Holders",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "other/fork", "permission": "read"}],
        }))
        .start()
        .await;

    // When alice removes other's fork from holders
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/holders/repos/other/fork")
            .await,
        204,
    );

    // Then bob keeps his copy, as he still reaches acme/private, whose access a private fork
    // of it inherits
    expect(client(&server, BOB).get("repos/bob/copy").await, 200);
}

#[tokio::test]
async fn a_fork_stays_while_its_owner_reaches_its_own_parent_through_another_team() {
    // Given readers, which gives bob acme/private, fork-readers, which gives bob dave's
    // private fork of it, and bob's private fork of dave's fork
    let server = setup()
        .entry(json!({
            "kind": "user", "login": "dave", "tokens": [{"token": DAVE}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "dave", "name": "fork",
            "fork_of": "acme/private", "visibility": "private",
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "copy",
            "fork_of": "dave/fork", "visibility": "private",
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Readers",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Fork Readers",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "dave/fork", "permission": "read"}],
        }))
        .start()
        .await;

    // When alice removes acme/private from readers
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/readers/repos/acme/private")
            .await,
        204,
    );

    // Then bob keeps his copy, as fork-readers still gives him dave/fork, its parent
    expect(client(&server, BOB).get("repos/bob/copy").await, 200);
}

#[tokio::test]
async fn deleting_a_team_keeps_a_fork_whose_parent_its_owner_never_reached() {
    // Given hub with two children, holders, which gives acme/private, and plain, which holds
    // bob, a collaborator of acme/private, and bob's private fork of dave's private fork of it,
    // which bob never reached
    let mut seed = setup();
    for entry in [
        json!({"kind": "user", "login": "dave", "tokens": [{"token": DAVE}]}),
        json!({
            "kind": "repository", "owner": "dave", "name": "fork",
            "fork_of": "acme/private", "visibility": "private",
        }),
        json!({
            "kind": "repository", "owner": "bob", "name": "copy",
            "fork_of": "dave/fork", "visibility": "private",
        }),
        json!({"kind": "team", "org": "acme", "name": "Hub"}),
        json!({
            "kind": "team", "org": "acme", "name": "Holders", "parent": "hub",
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Plain", "parent": "hub",
            "members": [{"login": "bob"}],
        }),
    ] {
        seed = seed.entry(entry);
    }
    let server = seed.start().await;
    let alice = client(&server, OWNER);
    expect(
        alice
            .call_json(
                Method::PUT,
                "repos/acme/private/collaborators/bob",
                &json!({"permission": "pull"}),
            )
            .await,
        204,
    );

    // When alice deletes hub
    expect(alice.call(Method::DELETE, "orgs/acme/teams/hub").await, 204);

    // Then bob's copy stays, as the deletion took no access to dave/fork from him
    expect(client(&server, BOB).get("repos/bob/copy").await, 200);
}

#[tokio::test]
async fn a_team_grant_upstream_beyond_the_access_depth_does_not_keep_a_fork() {
    // Given direct, which gives bob other's private direct fork of acme/private, bob's private
    // fork of other's fork, and far, which gives acme/private from above a chain of 32 teams
    // that ends in deep, whose member bob is
    let mut seed = setup()
        .entry(json!({
            "kind": "org", "login": "other", "members": [{"login": "alice", "role": "admin"}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "other", "name": "fork",
            "fork_of": "acme/private", "visibility": "private",
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "copy",
            "fork_of": "other/fork", "visibility": "private",
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Direct",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "other/fork", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Far",
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }));
    let mut parent = String::from("far");
    for level in 1..=32 {
        let name = format!("level-{level}");
        seed = seed.entry(json!({
            "kind": "team", "org": "acme", "name": name, "parent": parent,
        }));
        parent = name;
    }
    let server = seed
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Deep", "parent": parent,
            "members": [{"login": "bob"}],
        }))
        .start()
        .await;

    // When alice removes other/fork from direct
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/direct/repos/other/fork")
            .await,
        204,
    );

    // Then bob's copy goes, as far's grant lies beyond the 32 teams that access follows
    expect(client(&server, BOB).get("repos/bob/copy").await, 404);
}

#[tokio::test]
async fn a_team_write_reaches_forks_below_a_fork_of_the_same_organization() {
    // Given readers, bob's only way to acme/private, acme's own private fork bridge of it, and
    // bob's private fork of acme/bridge, which he reaches through readers' inherited grant
    let server = setup()
        .entry(json!({
            "kind": "repository", "owner": "acme", "name": "bridge",
            "fork_of": "acme/private", "visibility": "private",
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "work",
            "fork_of": "acme/bridge", "visibility": "private",
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Readers",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }))
        .start()
        .await;
    let bob = client(&server, BOB);
    expect(bob.get("repos/bob/work").await, 200);

    // When alice removes acme/private from readers
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/readers/repos/acme/private")
            .await,
        204,
    );

    // Then bob's fork goes, as only another organization's fork shields the forks below it
    expect(bob.get("repos/bob/work").await, 404);
}

#[tokio::test]
async fn a_team_lists_no_repository_its_organization_no_longer_owns() {
    // Given readers on acme/core, and alice, an owner of acme and of beta
    let server = setup()
        .entry(json!({
            "kind": "org", "login": "beta", "members": [{"login": "alice", "role": "admin"}],
        }))
        .entry(
            json!({"kind": "repository", "owner": "acme", "name": "core", "visibility": "private"}),
        )
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Readers", "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/core", "permission": "read"}],
        }))
        .start()
        .await;
    let alice = client(&server, OWNER);
    let before = expect(alice.get("orgs/acme/teams/readers/repos").await, 200);

    // When core moves to beta and alice lists readers' repositories again
    let moved = server
        .admin(
            Method::PATCH,
            "repos/acme/core",
            Some(&json!({"owner": "beta"})),
        )
        .await;
    assert_eq!(moved.status, StatusCode::OK);
    let after = expect(alice.get("orgs/acme/teams/readers/repos").await, 200);
    let team = expect(alice.get("orgs/acme/teams/readers").await, 200).json();
    let checked = alice.get("orgs/acme/teams/readers/repos/beta/core").await;

    // Then the list leaves beta/core out, as readers' grant on it no longer gives access, the
    // team's repos_count counts it no more, and the team's check of it answers 404
    assert_eq!(before.json()[0]["name"], "core");
    assert_eq!(ids(&after, "name"), Vec::<Value>::new());
    assert_eq!(team["repos_count"], 0);
    expect(checked, 404);
}

#[tokio::test]
async fn deleting_a_team_walks_no_fork_from_a_grant_its_organization_no_longer_reaches() {
    // Given acme/root, acme's fork bridge of it, dave's fork middle of acme/bridge and bob's fork
    // work of dave/middle, all private, and crew, which gives bob acme/root and dave/middle
    let mut seed = setup();
    for entry in [
        json!({"kind": "user", "login": "dave", "tokens": [{"token": DAVE}]}),
        json!({"kind": "org", "login": "beta", "members": [{"login": "alice", "role": "admin"}]}),
        json!({"kind": "repository", "owner": "acme", "name": "root", "visibility": "private"}),
        json!({
            "kind": "repository", "owner": "acme", "name": "bridge",
            "fork_of": "acme/root", "visibility": "private",
        }),
        json!({
            "kind": "repository", "owner": "dave", "name": "middle",
            "fork_of": "acme/bridge", "visibility": "private",
        }),
        json!({
            "kind": "repository", "owner": "bob", "name": "work",
            "fork_of": "dave/middle", "visibility": "private",
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Holders", "members": [{"login": "bob"}],
            "repositories": [
                {"repository": "acme/root", "permission": "read"},
                {"repository": "dave/middle", "permission": "read"},
            ],
        }),
    ] {
        seed = seed.entry(entry);
    }
    let server = seed.start().await;
    let moved = server
        .admin(
            Method::PATCH,
            "repos/acme/bridge",
            Some(&json!({"owner": "beta"})),
        )
        .await;
    assert_eq!(moved.status, StatusCode::OK);

    // When, with bridge moved to beta, alice deletes holders
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/holders")
            .await,
        204,
    );

    // Then bob's fork stays: the grant on dave/middle gave no access once acme no longer owned
    // its parent, and below acme/root it lies under beta's fork, which shields it
    expect(client(&server, BOB).get("repos/bob/work").await, 200);
}

#[tokio::test]
async fn a_grant_on_a_repository_the_team_org_no_longer_owns_keeps_no_fork() {
    // Given readers, which gives bob acme/core, bridgers, which gives him acme/bridge, acme's
    // private fork of core, and bob's private fork of acme/bridge
    let server = setup()
        .entry(json!({
            "kind": "org", "login": "beta", "members": [{"login": "alice", "role": "admin"}],
        }))
        .entry(
            json!({"kind": "repository", "owner": "acme", "name": "core", "visibility": "private"}),
        )
        .entry(json!({
            "kind": "repository", "owner": "acme", "name": "bridge",
            "fork_of": "acme/core", "visibility": "private",
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "work",
            "fork_of": "acme/bridge", "visibility": "private",
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Readers", "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/core", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Bridgers", "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/bridge", "permission": "read"}],
        }))
        .start()
        .await;
    let moved = server
        .admin(
            Method::PATCH,
            "repos/acme/core",
            Some(&json!({"owner": "beta"})),
        )
        .await;
    assert_eq!(moved.status, StatusCode::OK);

    // When, with core moved to beta, alice removes acme/bridge from bridgers
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/bridgers/repos/acme/bridge")
            .await,
        204,
    );

    // Then bob's fork goes, as readers' grant on core, which acme no longer owns, gives no
    // access, as hubdouble's access rule reads it
    expect(client(&server, BOB).get("repos/bob/work").await, 404);
}

#[tokio::test]
async fn an_individual_grant_upstream_does_not_keep_a_fork_whose_parent_access_ended() {
    // Given bob, a collaborator of acme/private, holders, his only way to other's private
    // direct fork of it, and bob's private fork of other's fork
    let mut seed = setup();
    for entry in [
        json!({
            "kind": "org", "login": "other", "members": [{"login": "alice", "role": "admin"}],
        }),
        json!({
            "kind": "repository", "owner": "other", "name": "fork",
            "fork_of": "acme/private", "visibility": "private",
        }),
        json!({
            "kind": "repository", "owner": "bob", "name": "copy",
            "fork_of": "other/fork", "visibility": "private",
        }),
        json!({
            "kind": "team", "org": "acme", "name": "Holders",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "other/fork", "permission": "read"}],
        }),
    ] {
        seed = seed.entry(entry);
    }
    let server = seed.start().await;
    let alice = client(&server, OWNER);
    expect(
        alice
            .call_json(
                Method::PUT,
                "repos/acme/private/collaborators/bob",
                &json!({"permission": "pull"}),
            )
            .await,
        204,
    );
    expect(client(&server, BOB).get("repos/acme/private").await, 200);

    // When alice removes other/fork from holders
    expect(
        alice
            .call(Method::DELETE, "orgs/acme/teams/holders/repos/other/fork")
            .await,
        204,
    );

    // Then bob's copy goes, as a private fork inherits only team permissions, so his own grant
    // on acme/private gives him no access to other/fork
    expect(client(&server, BOB).get("repos/bob/copy").await, 404);
}

#[tokio::test]
async fn a_team_repository_write_to_an_old_repository_name_redirects_to_the_new_one() {
    // Given acme/public renamed to acme/shiny, and acme/teams, whose name is also a segment of
    // the route, renamed to acme/team-docs
    let server = setup()
        .entry(json!({
            "kind": "repository", "owner": "acme", "name": "teams", "visibility": "public",
            "files": {"README.md": "# teams\n"},
        }))
        .start()
        .await;
    for (old, new) in [("public", "shiny"), ("teams", "team-docs")] {
        let renamed = server
            .admin(
                Method::PATCH,
                &format!("repos/acme/{old}"),
                Some(&json!({"name": new})),
            )
            .await;
        assert!(renamed.status.is_success(), "{:?}", renamed.body);
    }
    let alice = client(&server, OWNER);

    // When alice adds and removes each under its old name, once with an escaped letter
    for (old, new) in [
        ("public", "shiny"),
        ("teams", "team-docs"),
        ("%70ublic", "shiny"),
    ] {
        let path = format!("orgs/acme/teams/crew/repos/acme/{old}");
        let answers = [
            alice.call_json(Method::PUT, &path, &json!({})).await,
            alice.call(Method::DELETE, &path).await,
        ];

        // Then each is a 307 to the route under the new name, as a write to an old name is
        for answer in answers {
            assert_eq!(
                answer.status,
                StatusCode::TEMPORARY_REDIRECT,
                "{:?}",
                answer.body
            );
            assert!(
                answer
                    .header("location")
                    .ends_with(&format!("/orgs/acme/teams/crew/repos/acme/{new}")),
                "{}",
                answer.header("location")
            );
        }
    }
}

#[tokio::test]
async fn edits_keep_a_name_sent_unchanged_and_refuse_a_null_repository_permission() {
    // Given a team named in another script under the slug dev, and crew on acme/private
    let server = setup()
        .entry(json!({"kind": "team", "org": "acme", "name": "开发", "slug": "dev"}))
        .start()
        .await;
    let alice = client(&server, OWNER);
    let repo = "orgs/acme/teams/crew/repos/acme/private";
    expect(
        alice
            .call_json(Method::PUT, repo, &json!({"permission": "pull"}))
            .await,
        204,
    );

    // When alice resends the name with a new description and a null repo_names, a member of the
    // create only, and sends a null permission
    let edited = alice
        .call_json(
            Method::PATCH,
            "orgs/acme/teams/dev",
            &json!({"name": "开发", "description": "Builds releases", "repo_names": null}),
        )
        .await;
    let null = alice
        .call_json(Method::PUT, repo, &json!({"permission": null}))
        .await;

    // Then the edit keeps the name and slug, and the null permission, which the description
    // gives no null, is refused without a change
    let edited = expect(edited, 201).json();
    assert_eq!(edited["slug"], "dev");
    assert_eq!(edited["description"], "Builds releases");
    expect(null, 422);
    let repos = expect(alice.get("orgs/acme/teams/crew/repos").await, 200);
    assert_eq!(repos.json()[0]["role_name"], "read");
}

#[tokio::test]
async fn a_repeated_team_invitation_keeps_its_time_and_inviter() {
    // Given carol invited to crew
    let server = setup().start().await;
    let alice = client(&server, OWNER);
    let path = "orgs/acme/teams/crew/memberships/carol";
    expect(alice.call_json(Method::PUT, path, &json!({})).await, 200);
    let first = expect(alice.get("orgs/acme/teams/crew/invitations").await, 200).json();

    // When alice sends the same invitation a minute later as a maintainer role
    server.clock.advance(60);
    expect(
        alice
            .call_json(Method::PUT, path, &json!({"role": "maintainer"}))
            .await,
        200,
    );

    // Then the invitation keeps its first time, and the membership takes the new role
    let again = expect(alice.get("orgs/acme/teams/crew/invitations").await, 200).json();
    assert_eq!(again[0]["created_at"], first[0]["created_at"]);
    assert_eq!(again[0]["id"], first[0]["id"]);
    let membership = expect(alice.get(path).await, 200).json();
    assert_eq!(membership["role"], "maintainer");
}

#[tokio::test]
async fn removing_a_direct_fork_from_a_team_deletes_the_private_forks_of_it_that_lose_access() {
    // Given other's private direct fork of acme/private on readers, bob's only way to it, and
    // bob's private fork of that fork
    let server = setup()
        .entry(json!({
            "kind": "org", "login": "other", "members": [{"login": "alice", "role": "admin"}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "other", "name": "fork",
            "fork_of": "acme/private", "visibility": "private",
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Readers", "members": [{"login": "bob"}],
            "repositories": [{"repository": "other/fork", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "copy",
            "fork_of": "other/fork", "visibility": "private",
        }))
        .start()
        .await;
    let bob = client(&server, BOB);
    expect(bob.get("repos/bob/copy").await, 200);

    // When alice removes other/fork from readers
    expect(
        client(&server, OWNER)
            .call(Method::DELETE, "orgs/acme/teams/readers/repos/other/fork")
            .await,
        204,
    );

    // Then bob's fork of it is gone, as he lost the access the team gave
    expect(bob.get("repos/bob/copy").await, 404);
}

#[tokio::test]
async fn moving_a_team_from_its_parent_deletes_the_forks_of_members_who_lose_inherited_access() {
    // Given upper, which gives acme/private, lower under it with bob and a grant on bob's
    // private fork of acme/private
    let server = setup()
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Upper",
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Lower", "parent": "upper",
            "members": [{"login": "bob"}],
            "repositories": [{"repository": "bob/private-fork", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "private-fork",
            "fork_of": "acme/private", "visibility": "private",
        }))
        .start()
        .await;
    let bob = client(&server, BOB);
    expect(bob.get("repos/bob/private-fork").await, 200);

    // When alice takes lower out of upper
    let edited = client(&server, OWNER)
        .call_json(
            Method::PATCH,
            "orgs/acme/teams/lower",
            &json!({"parent_team_id": null}),
        )
        .await;

    // Then bob, who reached acme/private only through upper, loses his fork, and the answer
    // counts lower's repositories as they are after that
    let edited = expect(edited, 201).json();
    expect(bob.get("repos/bob/private-fork").await, 404);
    assert_eq!(edited["repos_count"], 0);
}

#[tokio::test]
async fn moving_a_team_under_a_grant_beyond_the_access_depth_deletes_the_lost_forks() {
    // Given near, which gives acme/private, lower under it with bob and bob's private fork,
    // and a chain of 32 teams below far, which gives acme/private too
    let mut builder = setup()
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Near",
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Lower", "parent": "near",
            "members": [{"login": "bob"}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "private-fork",
            "fork_of": "acme/private", "visibility": "private",
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Far",
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }));
    let mut parent = String::from("far");
    for level in 1..=32 {
        let name = format!("level-{level}");
        builder = builder.entry(json!({
            "kind": "team", "org": "acme", "name": name, "parent": parent,
        }));
        parent = name;
    }
    let server = builder.start().await;
    let alice = client(&server, OWNER);
    let bob = client(&server, BOB);
    let deepest = expect(alice.get("orgs/acme/teams/level-32").await, 200).json();
    expect(bob.get("repos/bob/private-fork").await, 200);

    // When alice moves lower under the deepest team of the chain
    let edited = alice
        .call_json(
            Method::PATCH,
            "orgs/acme/teams/lower",
            &json!({"parent_team_id": deepest["id"]}),
        )
        .await;

    // Then bob, for whom far's grant lies beyond the depth that access follows, has lost
    // acme/private, and his private fork of it goes
    expect(edited, 201);
    expect(bob.get("repos/acme/private").await, 404);
    expect(bob.get("repos/bob/private-fork").await, 404);
}

#[tokio::test]
async fn an_invitation_whose_inviter_was_deleted_names_the_ghost() {
    // Given alice's invitation of carol to child, which bob maintains
    let server = setup().start().await;
    expect(
        client(&server, OWNER)
            .call_json(
                Method::PUT,
                "orgs/acme/teams/child/memberships/carol",
                &json!({}),
            )
            .await,
        200,
    );

    // When the admin API deletes alice, and bob lists child's invitations
    let deleted = server.admin(Method::DELETE, "user/alice", None).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let invitations = expect(
        client(&server, BOB)
            .get("orgs/acme/teams/child/invitations")
            .await,
        200,
    )
    .json();

    // Then the invitation names GitHub's ghost as its inviter, as every deleted actor, and
    // carries the source and the teams link of the description's example
    assert_eq!(invitations[0]["login"], "carol");
    assert_eq!(invitations[0]["inviter"]["login"], "ghost");
    assert_eq!(invitations[0]["invitation_source"], "member");
    let teams_url = invitations[0]["invitation_teams_url"]
        .as_str()
        .unwrap_or_default();
    assert!(
        teams_url.ends_with(&format!(
            "/organizations/{}/invitations/{}/teams",
            fixture::ORG_ID,
            invitations[0]["id"]
        )),
        "{teams_url}"
    );
}

#[tokio::test]
async fn removing_an_org_member_from_two_teams_keeps_the_grant_of_a_deleted_fork_gone() {
    // Given bob in gate, his only way to acme/private, and in holders, which holds his private
    // fork of it
    let server = setup()
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Gate", "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/private", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Holders", "members": [{"login": "bob"}],
            "repositories": [{"repository": "bob/private-fork", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "repository", "owner": "bob", "name": "private-fork",
            "fork_of": "acme/private", "visibility": "private",
        }))
        .start()
        .await;
    let alice = client(&server, OWNER);

    // When alice removes bob from acme
    expect(
        alice.call(Method::DELETE, "orgs/acme/members/bob").await,
        204,
    );

    // Then holders keeps no grant on the deleted fork
    let holders = expect(alice.get("orgs/acme/teams/holders").await, 200).json();
    assert_eq!(holders["repos_count"], 0);
}

#[tokio::test]
async fn the_admin_api_adds_an_invited_user_to_a_team_as_pending_as_rest_does() {
    // Given carol with a pending invitation to acme
    let server = setup().start().await;
    let invited = server
        .admin(
            Method::PUT,
            "org/acme/members/carol",
            Some(&json!({"state": "pending"})),
        )
        .await;
    assert_eq!(invited.status, StatusCode::NO_CONTENT);

    // When the admin API adds her to crew
    let added = server
        .admin(
            Method::PUT,
            "team/acme/crew/members/carol",
            Some(&json!({})),
        )
        .await;

    // Then her crew membership waits for her, as the REST route makes it
    assert_eq!(added.status, StatusCode::NO_CONTENT, "{:?}", added.body);
    let membership = client(&server, OWNER)
        .get("orgs/acme/teams/crew/memberships/carol")
        .await;
    assert_eq!(expect(membership, 200).json()["state"], "pending");
}

#[tokio::test]
async fn a_team_create_refuses_an_archived_repository_and_one_behind_sso() {
    // Given acme's archived repository and a private fork of acme/private in the SSO-enforced
    // acme-sso, where alice, an owner of both, has no SSO
    let server = setup()
        .entry(json!({
            "kind": "repository", "owner": "acme", "name": "old", "visibility": "public",
            "archived": true, "files": {"README.md": "# old\n"},
        }))
        .entry(json!({
            "kind": "repository", "owner": "acme-sso", "name": "fork",
            "fork_of": "acme/private", "visibility": "private",
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Holders",
            "repositories": [{"repository": "acme-sso/fork", "permission": "read"}],
        }))
        .start()
        .await;
    let alice = client(&server, OWNER);

    // When alice creates a team with each, and lists the repositories of holders
    let archived = alice
        .post(
            "orgs/acme/teams",
            &json!({"name": "Old", "repo_names": ["acme/old"]}),
        )
        .await;
    let behind_sso = alice
        .post(
            "orgs/acme/teams",
            &json!({"name": "Guarded", "repo_names": ["acme-sso/fork"]}),
        )
        .await;
    let listed = expect(alice.get("orgs/acme/teams/holders/repos").await, 200);

    // Then GitHub keeps teams off an archived repository, and the fork behind SSO is neither
    // added nor listed
    expect(archived, 403);
    expect(behind_sso, 422);
    assert_eq!(ids(&listed, "full_name"), Vec::<Value>::new());
}

fn user_token(server: &TestServer, token: &str, user_id: i64, app_id: i64) {
    scoped_token(server, token, user_id, app_id, None);
}

struct Scope {
    installation_id: i64,
    repo_ids: Option<Vec<i64>>,
    permissions: &'static [(&'static str, Access)],
}

fn scoped_token(
    server: &TestServer,
    token: &str,
    user_id: i64,
    app_id: i64,
    scope: Option<&Scope>,
) {
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: token.into(),
                kind: TokenKind::User,
                user_id: Some(user_id),
                app_id: Some(app_id),
                installation_id: scope.map(|s| s.installation_id),
                repo_ids: scope.and_then(|s| s.repo_ids.clone()),
                permissions: scope.map_or_else(BTreeMap::new, |s| {
                    s.permissions
                        .iter()
                        .map(|(name, access)| ((*name).to_owned(), *access))
                        .collect()
                }),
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

async fn scoped_server() -> TestServer {
    let server = setup()
        .entry(json!({
            "kind": "org", "login": "beta", "members": [{"login": "bob", "role": "admin"}],
        }))
        .entry(json!({
            "kind": "team", "org": "beta", "name": "Hidden", "privacy": "secret",
            "members": [{"login": "bob"}],
        }))
        .entry(json!({
            "kind": "app", "id": 4401, "slug": "scoped", "owner": "acme",
            "public_key": fixture::APP_PUBLIC_KEY, "events": [],
            "permissions": {"members": "write", "administration": "write", "metadata": "read"},
        }))
        .entry(json!({
            "kind": "installation", "id": 5401, "app": "scoped", "account": "acme",
            "repository_selection": "all",
            "permissions": {"members": "write", "administration": "write", "metadata": "read"},
        }))
        .entry(json!({
            "kind": "installation", "id": 5402, "app": "scoped", "account": "beta",
            "repository_selection": "all",
            "permissions": {"members": "write", "administration": "write", "metadata": "read"},
        }))
        .start()
        .await;
    let full = &[
        ("members", Access::Write),
        ("administration", Access::Write),
    ];
    scoped_token(
        &server,
        "ghu_a11ce_scoped_to_acme_private",
        fixture::ALICE_ID,
        4401,
        Some(&Scope {
            installation_id: 5401,
            repo_ids: Some(vec![fixture::PRIVATE_REPO_ID]),
            permissions: full,
        }),
    );
    scoped_token(
        &server,
        "ghu_a11ce_scoped_to_members",
        fixture::ALICE_ID,
        4401,
        Some(&Scope {
            installation_id: 5401,
            repo_ids: None,
            permissions: &[("members", Access::Write)],
        }),
    );
    scoped_token(
        &server,
        "ghu_b0b_scoped_to_acme",
        fixture::BOB_ID,
        4401,
        Some(&Scope {
            installation_id: 5401,
            repo_ids: None,
            permissions: full,
        }),
    );
    server
}

#[tokio::test]
async fn a_scoped_app_user_token_reaches_only_its_repositories_permissions_and_organization() {
    // Given an App installed on acme, with every repository, and on beta, where bob is in a
    // secret team; alice's tokens scoped to acme's installation, one to acme/private with
    // members and administration write and one with members write alone; and bob's token
    // scoped to acme
    let server = scoped_server().await;

    // When alice creates teams with a repository outside her token's list, and without the
    // token's administration permission, and bob lists his teams
    let outside = client(&server, "ghu_a11ce_scoped_to_acme_private")
        .post(
            "orgs/acme/teams",
            &json!({"name": "Outside", "repo_names": ["acme/public"]}),
        )
        .await;
    let unpermitted = client(&server, "ghu_a11ce_scoped_to_members")
        .post(
            "orgs/acme/teams",
            &json!({"name": "Unpermitted", "repo_names": ["acme/private"]}),
        )
        .await;
    let teams = expect(
        client(&server, "ghu_b0b_scoped_to_acme")
            .get("user/teams")
            .await,
        200,
    );

    // Then both creates are refused, as a scoped token reaches only its repositories, which
    // makes acme/public one the caller cannot name, and its permissions; and bob's list leaves
    // out beta, which the token is not scoped to
    let outside = &expect(outside, 422).json()["errors"][0];
    assert_eq!(outside["field"], "repo_names");
    assert_eq!(
        expect(unpermitted, 403).header("x-accepted-github-permissions"),
        "administration=write,members=read"
    );
    let orgs: Vec<Value> = teams
        .json()
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| t["organization"]["login"].clone())
        .collect();
    assert_eq!(orgs, vec![json!("acme"); 3]);

    // When alice lists root's repositories with the token scoped to acme/private
    let repos = expect(
        client(&server, "ghu_a11ce_scoped_to_acme_private")
            .get("orgs/acme/teams/root/repos")
            .await,
        200,
    );

    // Then the public acme/public, outside the token's repositories, is left out
    assert_eq!(ids(&repos, "full_name"), Vec::<Value>::new());
}

#[tokio::test]
async fn a_first_description_names_the_empty_one_it_replaces_in_team_edited() {
    // Given root, seeded without a description
    let server = setup().start().await;

    // When alice gives it one
    expect(
        client(&server, OWNER)
            .call_json(
                Method::PATCH,
                "orgs/acme/teams/root",
                &json!({"description": "Owns releases"}),
            )
            .await,
        201,
    );

    // Then team edited names the change, from the empty description
    let events = deliveries(&server).await;
    assert_eq!(names(&events), ["team.edited"]);
    assert_eq!(events[0].1["changes"], json!({"description": {"from": ""}}));
}

#[tokio::test]
async fn an_app_user_token_adds_to_a_new_team_only_repositories_its_installation_selects() {
    // Given an App on acme with members and administration write whose installation selects
    // only acme/private, and alice's user token of it
    let server = setup()
        .entry(json!({
            "kind": "app", "id": 4201, "slug": "narrow", "owner": "acme",
            "public_key": fixture::APP_PUBLIC_KEY, "events": [],
            "permissions": {"members": "write", "administration": "write", "metadata": "read"},
        }))
        .entry(json!({
            "kind": "installation", "id": 5201, "app": "narrow", "account": "acme",
            "repositories": ["private"],
            "permissions": {"members": "write", "administration": "write", "metadata": "read"},
        }))
        .start()
        .await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: NARROW_USER.into(),
                kind: TokenKind::User,
                user_id: Some(fixture::ALICE_ID),
                app_id: Some(4201),
                installation_id: None,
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
    let alice = client(&server, NARROW_USER);

    // When alice creates a team with the public acme/public, which the installation does not
    // select, and one with acme/private
    let outside = alice
        .post(
            "orgs/acme/teams",
            &json!({"name": "Outside", "repo_names": ["acme/public"]}),
        )
        .await;
    let inside = alice
        .post(
            "orgs/acme/teams",
            &json!({"name": "Inside", "repo_names": ["acme/private"]}),
        )
        .await;

    // Then only the repository that the installation selects joins a team, as a user token
    // reaches only what both the user and the App reach, so acme/public is one it cannot name
    let outside = &expect(outside, 422).json()["errors"][0];
    assert_eq!(outside["field"], "repo_names");
    assert_eq!(expect(inside, 201).json()["repos_count"], 1);

    // When alice lists root's repositories with the same token
    let repos = expect(alice.get("orgs/acme/teams/root/repos").await, 200);

    // Then acme/public, which the installation does not select, is left out
    assert_eq!(ids(&repos, "full_name"), Vec::<Value>::new());
}

#[tokio::test]
async fn deleting_a_user_or_a_team_leaves_no_pending_membership_or_default_permission() {
    // Given carol's pending membership of crew and child's default permission push
    let server = setup().start().await;
    let alice = client(&server, OWNER);
    expect(
        alice
            .call_json(
                Method::PUT,
                "orgs/acme/teams/crew/memberships/carol",
                &json!({}),
            )
            .await,
        200,
    );
    expect(
        alice
            .call_json(
                Method::PATCH,
                "orgs/acme/teams/child",
                &json!({"permission": "push"}),
            )
            .await,
        201,
    );
    let stored = server.admin(Method::GET, "team/acme/child", None).await;
    assert_eq!(stored.json()["permission"], "push");

    let rows = || {
        server
            .server
            .services()
            .store
            .view(|tx| {
                Ok(BTreeMap::from([
                    (
                        "invitations",
                        tx.table::<TeamInvitations>()
                            .of_user(fixture::CAROL_ID)
                            .count(),
                    ),
                    (
                        "permissions",
                        usize::from(tx.table::<TeamPermissions>().holds(CHILD)),
                    ),
                ]))
            })
            .unwrap_or_else(|error| panic!("{error}"))
    };
    assert_eq!(
        rows(),
        BTreeMap::from([("invitations", 1), ("permissions", 1)])
    );

    // When carol and then root, with child under it, are deleted
    for path in ["user/carol", "team/acme/root"] {
        let answer = server.admin(Method::DELETE, path, None).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT, "{path}");
    }

    // Then neither side table keeps a row for them
    assert_eq!(
        rows(),
        BTreeMap::from([("invitations", 0), ("permissions", 0)])
    );
}
