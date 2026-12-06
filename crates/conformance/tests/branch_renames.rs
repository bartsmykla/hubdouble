#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails loudly on a broken fixture"
)]

use std::collections::BTreeMap;

use http::{Method, StatusCode};
use hubdouble_api_gitdata::BranchRenames;
use hubdouble_model::{Access, ApiError, Clock, Token, TokenKind};
use hubdouble_store::{Deleted, Installations, Repos, Tokens};
use hubdouble_testkit::fixture::{
    self, ALICE_TOKEN, APP_ID, BOB_TOKEN, INSTALLATION_ID, WEBHOOK_SECRET,
};
use hubdouble_testkit::{Answer, GoGithub, Graphql, TestServer};
use serde_json::{Value, json};

const APP_TOKEN: &str = "ghs_branch_renames_contents_write";

async fn server() -> TestServer {
    server_with(
        "write",
        &[
            json!({"kind": "ruleset", "repository": "acme/public", "name": "keep develop",
                   "target": "branch", "enforcement": "active", "bypass_actors": [],
                   "conditions": {"ref_name": {"include": ["refs/heads/develop"], "exclude": []}},
                   "rules": [{"type": "non_fast_forward"}]}),
        ],
    )
    .await
}

async fn server_with(bob: &str, extra: &[Value]) -> TestServer {
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for mut entry in fixture::seed() {
        if entry["kind"] == "app" {
            entry["events"] = json!([
                "push",
                "create",
                "delete",
                "pull_request",
                "issues",
                "repository",
                "status",
                "release"
            ]);
        }
        if entry["kind"] == "repository" && entry["name"] == fixture::PUBLIC_REPO {
            entry["collaborators"] = json!([{"login": "bob", "permission": bob}]);
        }
        builder = builder.entry(entry);
    }
    for entry in extra {
        builder = builder.entry(entry.clone());
    }
    let s = builder.start().await;
    let now = s.clock.now();
    s.server
        .services()
        .store
        .update_quiet(|tx| {
            let mut installation =
                (**tx.table::<Installations>().get(INSTALLATION_ID).unwrap()).clone();
            installation
                .permissions
                .insert("contents".to_owned(), Access::Write);
            tx.table_mut::<Installations>().replace(installation)?;
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: APP_TOKEN.into(),
                kind: TokenKind::Installation,
                app_id: Some(APP_ID),
                installation_id: Some(INSTALLATION_ID),
                user_id: None,
                repo_ids: None,
                permissions: BTreeMap::from([("contents".to_owned(), Access::Write)]),
                scopes: vec![],
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: now,
            })?;
            Ok(())
        })
        .unwrap();
    s
}

async fn rename(client: &GoGithub, branch: &str, body: &Value) -> Answer {
    client
        .post(&format!("repos/acme/public/branches/{branch}/rename"), body)
        .await
}

async fn tip(client: &GoGithub, branch: &str) -> Answer {
    client
        .get(&format!("repos/acme/public/branches/{branch}"))
        .await
}

#[tokio::test]
async fn renaming_a_branch_moves_its_tip_and_sends_create_delete_and_push() {
    // Given feature, one commit ahead of main
    let s = server().await;
    let client = GoGithub::new(&s).with_token(BOB_TOKEN);
    let before = tip(&client, "feature").await.json();

    // When a writer renames it
    let renamed = rename(&client, "feature", &json!({"new_name": "feature-renamed"})).await;

    // Then it answers 201 with the branch under its new name at the same commit, and the old name is gone
    assert_eq!(renamed.status, StatusCode::CREATED, "{:?}", renamed.json());
    let body = renamed.json();
    assert_eq!(body["name"], "feature-renamed");
    assert_eq!(body["commit"]["sha"], before["commit"]["sha"]);
    let own = body["_links"]["self"].as_str().unwrap();
    assert!(own.ends_with("/branches/feature-renamed"), "{own}");
    assert_eq!(
        tip(&client, "feature").await.status,
        StatusCode::MOVED_PERMANENTLY
    );
    assert_eq!(
        tip(&client, "feature-renamed").await.json()["commit"]["sha"],
        before["commit"]["sha"]
    );

    // And the webhooks are those of a created and a deleted branch, as the create, delete and push docs describe them
    let drained = s.admin(Method::POST, "hooks/drain", None).await;
    assert_eq!(drained.status, StatusCode::NO_CONTENT);
    let deliveries = s.deliveries_in_queue_order().await;
    let events: Vec<(String, Value)> = deliveries
        .iter()
        .map(|d| {
            assert!(d.signed_with(WEBHOOK_SECRET));
            (d.header("x-github-event").to_owned(), d.json())
        })
        .collect();
    let created = events
        .iter()
        .find(|(e, _)| e == "create")
        .map(|(_, p)| p)
        .unwrap();
    assert_eq!(created["ref"], "feature-renamed");
    assert_eq!(created["ref_type"], "branch");
    let deleted = events
        .iter()
        .find(|(e, _)| e == "delete")
        .map(|(_, p)| p)
        .unwrap();
    assert_eq!(deleted["ref"], "feature");
    assert_eq!(deleted["sender"]["login"], "bob");
    let mut kinds: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
    kinds.sort_unstable();
    assert_eq!(kinds, ["create", "delete", "push", "push"]);
    let pushes: Vec<&Value> = events
        .iter()
        .filter(|(e, _)| e == "push")
        .map(|(_, p)| p)
        .collect();
    assert!(
        pushes
            .iter()
            .any(|p| p["ref"] == "refs/heads/feature-renamed"
                && p["created"] == true
                && p["after"] == before["commit"]["sha"])
    );
    assert!(pushes.iter().any(|p| p["ref"] == "refs/heads/feature"
        && p["deleted"] == true
        && p["before"] == before["commit"]["sha"]));
}

#[tokio::test]
async fn renaming_the_default_branch_needs_admin_and_moves_the_default() {
    // Given main, the default branch, a writer, an installation with contents write and an org admin
    let s = server().await;
    let bob = GoGithub::new(&s).with_token(BOB_TOKEN);
    let app = GoGithub::new(&s).with_token(APP_TOKEN);
    let alice = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When each renames main
    let by_writer = rename(&bob, "main", &json!({"new_name": "trunk"})).await;
    let by_app = rename(&app, "main", &json!({"new_name": "trunk"})).await;
    let by_admin = rename(&alice, "main", &json!({"new_name": "trunk"})).await;

    // Then only the admin may, as the docs say, and the repository's default branch is the new name
    assert_eq!(by_writer.status, StatusCode::FORBIDDEN);
    assert_eq!(by_app.status, StatusCode::FORBIDDEN);
    assert!(
        by_app
            .header("x-accepted-github-permissions")
            .contains("administration=write")
    );
    assert_eq!(
        by_admin.status,
        StatusCode::CREATED,
        "{:?}",
        by_admin.json()
    );
    assert_eq!(by_admin.json()["name"], "trunk");
    let repo = alice.get("repos/acme/public").await.json();
    assert_eq!(repo["default_branch"], "trunk");
    assert_eq!(
        tip(&alice, "main").await.status,
        StatusCode::MOVED_PERMANENTLY
    );
}

#[tokio::test]
async fn a_branch_under_a_ruleset_needs_admin_to_rename() {
    // Given develop, which an active ruleset covers
    let s = server().await;
    let bob = GoGithub::new(&s).with_token(BOB_TOKEN);
    let alice = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When a writer and an admin rename it
    let by_writer = rename(&bob, "develop", &json!({"new_name": "development"})).await;
    let by_admin = rename(&alice, "develop", &json!({"new_name": "development"})).await;

    // Then only the admin may, as the renaming docs say for a branch under a repository ruleset
    assert_eq!(by_writer.status, StatusCode::FORBIDDEN);
    assert_eq!(by_admin.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_rename_refuses_a_missing_branch_a_taken_name_and_a_missing_name() {
    // Given acme/public with develop, feature and main
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When a missing branch is renamed, feature is renamed to develop, and a rename names no new name
    let missing = rename(&client, "nope", &json!({"new_name": "other"})).await;
    let taken = rename(&client, "feature", &json!({"new_name": "develop"})).await;
    let unnamed = rename(&client, "feature", &json!({})).await;
    let invalid = rename(&client, "feature", &json!({"new_name": "bad..name"})).await;

    // Then the first is 404, the others 422, and feature keeps its name
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(taken.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(unnamed.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(invalid.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(tip(&client, "feature").await.status, StatusCode::OK);
}

fn default_branch_ruleset(bypass: &Value) -> Value {
    json!({"kind": "ruleset", "repository": "acme/public", "name": "no force pushes",
           "target": "branch", "enforcement": "active", "bypass_actors": bypass,
           "conditions": {"ref_name": {"include": ["~DEFAULT_BRANCH"], "exclude": []}},
           "rules": [{"type": "non_fast_forward"}]})
}

#[tokio::test]
async fn a_default_branch_that_blocks_force_pushes_is_renamed_only_by_a_bypass_actor() {
    // Given main under a rule that blocks force pushes, once without a bypass actor and once
    // with organization admins as bypass actors
    let held = server_with("write", &[default_branch_ruleset(&json!([]))]).await;
    let bypassed = server_with(
        "write",
        &[default_branch_ruleset(&json!([
            {"actor_id": null, "actor_type": "OrganizationAdmin", "bypass_mode": "always"}
        ]))],
    )
    .await;

    // When the organization admin renames main on each
    let refused = rename(
        &GoGithub::new(&held).with_token(ALICE_TOKEN),
        "main",
        &json!({"new_name": "trunk"}),
    )
    .await;
    let allowed = rename(
        &GoGithub::new(&bypassed).with_token(ALICE_TOKEN),
        "main",
        &json!({"new_name": "trunk"}),
    )
    .await;

    // Then only the bypass actor may, as the rules docs say for blocked force pushes, and the refused rename moves nothing
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let alice = GoGithub::new(&held).with_token(ALICE_TOKEN);
    assert_eq!(tip(&alice, "main").await.status, StatusCode::OK);
    assert_eq!(
        alice.get("repos/acme/public").await.json()["default_branch"],
        "main"
    );
    assert_eq!(allowed.status, StatusCode::CREATED, "{:?}", allowed.json());

    // And the answer shows trunk protected, as the ruleset of the default branch now covers it
    assert_eq!(allowed.json()["protected"], true);
}

#[tokio::test]
async fn a_repository_admin_keeps_a_branch_under_its_organization_rulesets() {
    // Given an organization ruleset on dev* branches, and bob as a repository admin who is no organization admin
    let s = server_with(
        "admin",
        &[
            json!({"kind": "ruleset", "org": "acme", "name": "dev branches",
                   "target": "branch", "enforcement": "active", "bypass_actors": [],
                   "conditions": {"ref_name": {"include": ["refs/heads/dev*"], "exclude": []},
                                  "repository_name": {"include": ["~ALL"], "exclude": []}},
                   "rules": [{"type": "deletion"}]}),
        ],
    )
    .await;
    let bob = GoGithub::new(&s).with_token(BOB_TOKEN);
    let alice = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When bob renames develop out of the ruleset, then within it, and alice renames it out of it
    let out_by_bob = rename(&bob, "develop", &json!({"new_name": "staging"})).await;
    let within_by_bob = rename(&bob, "develop", &json!({"new_name": "devel"})).await;
    let out_by_owner = rename(&alice, "devel", &json!({"new_name": "staging"})).await;

    // Then a repository admin may only keep the branch under the same organization rulesets,
    // and an organization admin may rename it freely, as the organization rename docs say
    assert_eq!(out_by_bob.status, StatusCode::FORBIDDEN);
    assert_eq!(within_by_bob.status, StatusCode::CREATED);
    assert_eq!(out_by_owner.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_branch_that_open_pull_requests_are_based_on_keeps_its_name() {
    // Given an open pull request from feature into develop
    let s = server_with(
        "write",
        &[
            json!({"kind": "pull_request", "repository": "acme/public", "user": "alice",
                 "title": "feature into develop", "head": "feature", "base": "develop"}),
        ],
    )
    .await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When develop is renamed, and then feature, the head of that pull request
    let base = rename(&client, "develop", &json!({"new_name": "development"})).await;
    let head = rename(&client, "feature", &json!({"new_name": "feature-2"})).await;

    // Then the base rename is refused, so the pull request stays open on develop instead of
    // being closed by a deletion (GitHub would retarget it, which hubdouble cannot, docs/fidelity.md)
    assert_eq!(base.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(tip(&client, "develop").await.status, StatusCode::OK);
    let pull = client.get("repos/acme/public/pulls/1").await.json();
    assert_eq!(pull["state"], "open");
    assert_eq!(pull["base"]["ref"], "develop");
    assert_eq!(head.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_rename_does_not_create_a_branch_that_a_creation_rule_restricts() {
    // Given an active ruleset that restricts the creation of release/* branches, without bypass actors
    let s = server_with(
        "write",
        &[
            json!({"kind": "ruleset", "repository": "acme/public", "name": "release branches",
                   "target": "branch", "enforcement": "active", "bypass_actors": [],
                   "conditions": {"ref_name": {"include": ["refs/heads/release/*"], "exclude": []}},
                   "rules": [{"type": "creation"}]}),
        ],
    )
    .await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When feature is renamed into that pattern
    let renamed = rename(&client, "feature", &json!({"new_name": "release/v1"})).await;

    // Then the rename is refused, as "Restrict creations" lets only bypass actors create such
    // branches, and feature keeps its name
    assert_eq!(renamed.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(tip(&client, "feature").await.status, StatusCode::OK);
    assert_eq!(
        tip(&client, "release%2Fv1").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_branch_name_cannot_sit_below_or_above_another_branch() {
    // Given develop, feature and main
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let main = tip(&client, "main").await.json()["commit"]["sha"].clone();

    let repository_id = client.get("repos/acme/public").await.json()["node_id"].clone();

    // When feature is renamed below develop, and a ref is created below main through REST and GraphQL
    let renamed = rename(&client, "feature", &json!({"new_name": "develop/v1"})).await;
    let created = client
        .post(
            "repos/acme/public/git/refs",
            &json!({"ref": "refs/heads/main/hotfix", "sha": main}),
        )
        .await;
    let through_graphql = Graphql::new(GoGithub::new(&s).with_token(ALICE_TOKEN))
        .query(
            "mutation($input: UpdateRefsInput!) { updateRefs(input: $input) { clientMutationId } }",
            &json!({"input": {"repositoryId": repository_id, "refUpdates": [
                {"name": "refs/heads/main/graphql", "afterOid": main,
                 "beforeOid": "0000000000000000000000000000000000000000"}]}}),
        )
        .await;

    // Then each is refused, as git keeps a ref name from being both a file and a directory
    // (GitHub refused such a push in turfbuild/turf-agentic-workflows issue 18), and nothing moved
    assert_eq!(renamed.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(created.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        through_graphql.json()["errors"][0]["type"],
        "UNPROCESSABLE",
        "{:?}",
        through_graphql.json()
    );
    assert_eq!(
        client
            .get("repos/acme/public/git/ref/heads/main/graphql")
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(tip(&client, "feature").await.status, StatusCode::OK);
    assert_eq!(
        tip(&client, "develop%2Fv1").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_old_name_of_a_renamed_branch_redirects_to_the_new_one() {
    // Given feature renamed to feature-2 and then to feature-3
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    for (old, new) in [("feature", "feature-2"), ("feature-2", "feature-3")] {
        let renamed = rename(&client, old, &json!({"new_name": new})).await;
        assert_eq!(renamed.status, StatusCode::CREATED);
    }

    // When the first name is read, then made again as a branch and read
    let moved = tip(&client, "feature").await;
    let main = tip(&client, "main").await.json()["commit"]["sha"].clone();
    let created = client
        .post(
            "repos/acme/public/git/refs",
            &json!({"ref": "refs/heads/feature", "sha": main}),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    let again = tip(&client, "feature").await;

    // Then the old name answers 301 to the branch's current name, as live
    // python/cpython branches/master answered for main on 2026-12-03, and a new branch of that name wins
    assert_eq!(moved.status, StatusCode::MOVED_PERMANENTLY);
    let location = moved.header("location").to_owned();
    assert!(
        location.ends_with("/repos/acme/public/branches/feature-3"),
        "{location}"
    );
    assert_eq!(moved.json()["url"], json!(location));
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(again.json()["commit"]["sha"], main);
}

#[tokio::test]
async fn a_reused_branch_name_ends_its_old_redirect() {
    // Given feature renamed to b and b to c, and a new b made and renamed to d
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let main = tip(&client, "main").await.json()["commit"]["sha"].clone();
    let create = |name: &'static str| {
        let client = &client;
        let main = main.clone();
        async move {
            let created = client
                .post(
                    "repos/acme/public/git/refs",
                    &json!({"ref": format!("refs/heads/{name}"), "sha": main}),
                )
                .await;
            assert_eq!(created.status, StatusCode::CREATED);
        }
    };
    for (old, new) in [("feature", "b"), ("b", "c")] {
        let renamed = rename(&client, old, &json!({"new_name": new})).await;
        assert_eq!(renamed.status, StatusCode::CREATED);
    }
    create("b").await;
    let renamed = rename(&client, "b", &json!({"new_name": "d"})).await;
    assert_eq!(renamed.status, StatusCode::CREATED);

    // When feature is read, and develop is renamed, made again, deleted and read
    let feature = tip(&client, "feature").await;
    let renamed = rename(&client, "develop", &json!({"new_name": "develop-2"})).await;
    assert_eq!(renamed.status, StatusCode::CREATED);
    create("develop").await;
    let deleted = client
        .call(Method::DELETE, "repos/acme/public/git/refs/heads/develop")
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let develop = tip(&client, "develop").await;

    // Then feature still leads to c, the branch it became, and a name that a new branch took
    // and lost no longer redirects
    assert_eq!(feature.status, StatusCode::MOVED_PERMANENTLY);
    let location = feature.header("location").to_owned();
    assert!(location.ends_with("/branches/c"), "{location}");
    assert_eq!(develop.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn deleting_a_repository_forgets_its_renamed_branches() {
    // Given a renamed branch of acme/public
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let renamed = rename(&client, "feature", &json!({"new_name": "feature-2"})).await;
    assert_eq!(renamed.status, StatusCode::CREATED);
    let held = |s: &TestServer| {
        s.server
            .services()
            .store
            .view(|tx| Ok(tx.table::<BranchRenames>().in_repo(fixture::PUBLIC_REPO_ID)))
            .unwrap()
    };
    assert_eq!(held(&s), 1);

    // When the repository is deleted
    s.server
        .services()
        .store
        .update(|tx| {
            let repo = tx
                .table::<Repos>()
                .get(fixture::PUBLIC_REPO_ID)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            tx.delete(&Deleted::Repo(repo))
        })
        .unwrap();

    // Then no renamed branch of it is left
    assert_eq!(held(&s), 0);
}

#[tokio::test]
async fn the_redirect_of_a_renamed_branch_escapes_its_new_name() {
    // Given feature renamed to a name with a character outside ASCII and a #
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let renamed = rename(&client, "feature", &json!({"new_name": "café#1"})).await;
    assert_eq!(renamed.status, StatusCode::CREATED, "{:?}", renamed.json());

    // When the old name is read
    let moved = tip(&client, "feature").await;

    // Then the 301 names the new branch with its name escaped, so Location is a URI
    assert_eq!(moved.status, StatusCode::MOVED_PERMANENTLY);
    let location = moved.header("location").to_owned();
    assert!(
        location.ends_with("/repos/acme/public/branches/caf%C3%A9%231"),
        "{location}"
    );
}

#[tokio::test]
async fn a_default_branch_rename_judges_the_new_name_as_the_default_branch() {
    // Given a ruleset that restricts creating any branch but the default branch
    let s = server_with(
        "write",
        &[
            json!({"kind": "ruleset", "repository": "acme/public", "name": "no new branches",
                 "target": "branch", "enforcement": "active", "bypass_actors": [],
                 "conditions": {"ref_name": {"include": ["~ALL"], "exclude": ["~DEFAULT_BRANCH"]}},
                 "rules": [{"type": "creation"}]}),
        ],
    )
    .await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When an admin renames main, the default branch, and then renames feature
    let default = rename(&client, "main", &json!({"new_name": "trunk"})).await;
    let other = rename(&client, "feature", &json!({"new_name": "feature-2"})).await;

    // Then trunk is judged as the default branch it becomes, as the organization rename docs judge
    // "the new branch name" by the rulesets that target it after the rename, so the rule leaves it
    // out, while the rename of feature creates a branch the rule restricts
    assert_eq!(default.status, StatusCode::CREATED, "{:?}", default.json());
    assert_eq!(other.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn the_redirect_of_a_branch_renamed_into_a_path_reaches_that_branch() {
    // Given feature renamed to feature/protection, whose unescaped path is the protection route of feature
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let renamed = rename(
        &client,
        "feature",
        &json!({"new_name": "feature/protection"}),
    )
    .await;
    assert_eq!(renamed.status, StatusCode::CREATED, "{:?}", renamed.json());

    // When the old name is read and its Location is followed
    let moved = tip(&client, "feature").await;
    assert_eq!(moved.status, StatusCode::MOVED_PERMANENTLY);
    let location = moved.header("location").to_owned();
    let path = location
        .split_once("/repos/")
        .map_or_else(String::new, |(_, rest)| format!("repos/{rest}"));
    let followed = client.get(&path).await;

    // Then the redirect names the branch with its slash escaped and answers the renamed branch,
    // not the protection of a branch called feature
    assert!(
        location.ends_with("/repos/acme/public/branches/feature%2Fprotection"),
        "{location}"
    );
    assert_eq!(followed.status, StatusCode::OK, "{:?}", followed.json());
    assert_eq!(followed.json()["name"], "feature/protection");
}

fn default_branch_check(enforce_on_create: bool) -> Value {
    json!({"kind": "ruleset", "repository": "acme/public", "name": "ci on the default",
           "target": "branch", "enforcement": "active", "bypass_actors": [],
           "conditions": {"ref_name": {"include": ["~DEFAULT_BRANCH"], "exclude": []}},
           "rules": [{"type": "required_status_checks", "parameters": {
               "strict_required_status_checks_policy": false,
               "do_not_enforce_on_create": !enforce_on_create,
               "required_status_checks": [{"context": "ci"}]}}]})
}

#[tokio::test]
async fn a_required_check_on_the_default_branch_holds_its_rename_until_it_passes() {
    // Given a required check ci on the default branch, enforced on creation, on one server
    // with ci not run, on one with ci passed on main's tip, and on one that skips creations
    let unmet = server_with("write", &[default_branch_check(true)]).await;
    let met = server_with("write", &[default_branch_check(true)]).await;
    let skipped = server_with("write", &[default_branch_check(false)]).await;
    let alice = |s: &TestServer| GoGithub::new(s).with_token(ALICE_TOKEN);
    let main = tip(&alice(&met), "main").await.json()["commit"]["sha"].clone();
    let status = alice(&met)
        .post(
            &format!(
                "repos/acme/public/statuses/{}",
                main.as_str().unwrap_or_default()
            ),
            &json!({"state": "success", "context": "ci"}),
        )
        .await;
    assert_eq!(status.status, StatusCode::CREATED);

    // When the admin renames main to trunk on each
    let body = json!({"new_name": "trunk"});
    let refused = rename(&alice(&unmet), "main", &body).await;
    let passed = rename(&alice(&met), "main", &body).await;
    let not_enforced = rename(&alice(&skipped), "main", &body).await;

    // Then the rename waits for the check, as docs/fidelity.md records for the creation rules
    // a rename runs, and the rule's do_not_enforce_on_create lets it through
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(passed.status, StatusCode::CREATED, "{:?}", passed.json());
    assert_eq!(
        not_enforced.status,
        StatusCode::CREATED,
        "{:?}",
        not_enforced.json()
    );
}
