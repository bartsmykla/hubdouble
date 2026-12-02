use std::sync::Arc;

use http::{Method, StatusCode};
use hubdouble_git::{Commit, EntryMode, FileChange, ObjectData, ObjectId, Signature};
use hubdouble_model::{Clock, Repo, Timestamp};
use hubdouble_store::Repos;
use hubdouble_testkit::fixture::{self, ALICE_ID, ALICE_TOKEN, BOB_ID, BOB_TOKEN, PUBLIC_REPO_ID};
use hubdouble_testkit::{Answer, Delivery, GoGithub, Graphql, TestServer};
use serde_json::{Value, json};

const REPO: &str = "repos/acme/public";
const PULL: &str = "repos/acme/public/pulls/1";
const MERGE_DOCS: &str = "https://docs.github.com/rest/branches/branches#merge-a-branch";
const PULL_MERGE_DOCS: &str = "https://docs.github.com/rest/pulls/pulls#merge-a-pull-request";

async fn server(extra: &[Value]) -> TestServer {
    server_where(extra, |_| {}).await
}

async fn private_server(extra: &[Value]) -> TestServer {
    server_where(extra, |repo| repo["visibility"] = json!("private")).await
}

async fn server_where(extra: &[Value], edit: impl Fn(&mut Value)) -> TestServer {
    let mut entries = fixture::seed();
    for entry in &mut entries {
        if entry["kind"] == "app" {
            entry["events"] = json!([
                "pull_request",
                "pull_request_review",
                "push",
                "create",
                "delete",
                "status"
            ]);
            entry["permissions"]["statuses"] = json!("read");
        }
        if entry["kind"] == "installation" {
            entry["permissions"]["statuses"] = json!("read");
        }
        if entry["kind"] == "repository" && entry["name"] == fixture::PUBLIC_REPO {
            entry["collaborators"] = json!([{"login": "bob", "permission": "write"}]);
            edit(entry);
        }
    }
    entries.extend(extra.iter().cloned());
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for entry in entries {
        builder = builder.entry(entry);
    }
    builder.start().await
}

fn ruleset(include: &str, bypass: &Value, rules: &Value) -> Value {
    json!({"kind": "ruleset", "repository": "acme/public", "name": "rules",
           "target": "branch", "enforcement": "active", "bypass_actors": bypass,
           "conditions": {"ref_name": {"include": [include], "exclude": []}},
           "rules": rules})
}

fn on_main(rules: &Value) -> Value {
    ruleset("~DEFAULT_BRANCH", &json!([]), rules)
}

fn required_checks(contexts: &[&str], on_create: bool) -> Value {
    let checks: Vec<_> = contexts.iter().map(|c| json!({"context": c})).collect();
    json!({"type": "required_status_checks", "parameters": {
        "strict_required_status_checks_policy": false, "do_not_enforce_on_create": !on_create,
        "required_status_checks": checks}})
}

fn reviews_rule(count: u64, dismiss_stale: bool, last_push: bool) -> Value {
    json!({"type": "pull_request", "parameters": {
        "required_approving_review_count": count, "dismiss_stale_reviews_on_push": dismiss_stale,
        "require_code_owner_review": false, "require_last_push_approval": last_push,
        "required_review_thread_resolution": false}})
}

fn pull_request() -> Value {
    json!({"kind": "pull_request", "repository": "acme/public", "user": "alice",
           "title": "feature", "head": "feature", "base": "main"})
}

fn client(server: &TestServer, token: &str) -> GoGithub {
    GoGithub::enterprise(server).with_token(token)
}

async fn tip(client: &GoGithub, branch: &str) -> String {
    let answer = client.get(&format!("{REPO}/git/ref/heads/{branch}")).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    answer.json()["object"]["sha"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

async fn status(client: &GoGithub, sha: &str, context: &str, state: &str) {
    let answer = client
        .post(
            &format!("{REPO}/statuses/{sha}"),
            &json!({"state": state, "context": context}),
        )
        .await;
    assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.json());
}

fn assert_refused(answer: &Answer, code: u16, docs: Option<&str>, step: &str) {
    let body = answer.json();
    assert_eq!(answer.status.as_u16(), code, "{step}: {body}");
    assert_eq!(body["status"], code.to_string(), "{step}");
    assert!(
        body["message"].as_str().is_some_and(|m| !m.is_empty()),
        "{step}"
    );
    if let Some(docs) = docs {
        assert_eq!(body["documentation_url"], docs, "{step}");
    }
}

async fn assert_no_ref_events(server: &TestServer, step: &str) {
    let sent: Vec<String> = deliveries(server)
        .await
        .iter()
        .map(|d| d.header("x-github-event").to_owned())
        .filter(|e| ["push", "create", "delete"].contains(&e.as_str()))
        .collect();
    assert_eq!(sent, Vec::<String>::new(), "{step}");
}

async fn merge_feature(client: &GoGithub) -> Answer {
    client
        .post(
            &format!("{REPO}/merges"),
            &json!({"base": "main", "head": "feature"}),
        )
        .await
}

fn commit(server: &TestServer, sender: i64, branch: &str, path: Option<&str>) -> ObjectId {
    let changes: Vec<_> = path
        .map(|path| write(path, "change\n"))
        .into_iter()
        .collect();
    commit_changes(server, sender, branch, &changes)
}

fn write(path: &str, text: &str) -> FileChange {
    FileChange::Write {
        path: path.into(),
        data: Arc::from(text.as_bytes()),
        mode: EntryMode::File,
    }
}

fn commit_changes(
    server: &TestServer,
    sender: i64,
    branch: &str,
    changes: &[FileChange],
) -> ObjectId {
    let services = server.server.services();
    let sig = Signature::seed();
    services
        .store
        .update(|tx| {
            let parent = services
                .git
                .resolve_ref(tx, PUBLIC_REPO_ID, &format!("refs/heads/{branch}"))
                .ok();
            Ok(services.git.commit(
                tx,
                PUBLIC_REPO_ID,
                sender,
                branch,
                parent,
                changes,
                "change",
                &sig,
                &sig,
                false,
            )?)
        })
        .unwrap_or_else(|e| panic!("commit to {branch}: {e:?}"))
}

#[tokio::test]
async fn a_ruleset_created_after_the_seed_may_hold_an_id_in_its_rule_parameters() {
    // Given
    let server = server(&[]).await;
    let mut body = on_main(&json!([{"type": "workflows", "parameters": {"workflows": [
        {"id": 1, "path": ".github/workflows/ci.yml", "repository_id": PUBLIC_REPO_ID}]}}]));
    body.as_object_mut().map(|fields| fields.remove("kind"));
    // When
    let created = server.admin(Method::POST, "ruleset", Some(&body)).await;
    // Then
    assert_eq!(created.status, StatusCode::CREATED);
}

#[tokio::test]
async fn post_merges_refuses_each_broken_rule_with_409_and_keeps_the_branch() {
    for rules in [
        json!([{"type": "update"}]),
        json!([reviews_rule(0, false, false)]),
        json!([{"type": "required_linear_history"}]),
        json!([{"type": "required_signatures"}]),
        json!([required_checks(&["ci"], true)]),
        json!([required_checks(&["ci", "build"], true)]),
        json!([{"type": "update"}, {"type": "required_linear_history"}]),
    ] {
        // Given a main whose active ruleset holds these rules, with no bypass actor
        let server = server(&[on_main(&rules)]).await;
        let alice = client(&server, ALICE_TOKEN);
        let before = tip(&alice, "main").await;
        deliveries(&server).await;
        // When the repository admin merges feature into main through POST /merges
        let answer = merge_feature(&alice).await;
        // Then GitHub refuses with 409, main stays and no push goes out
        assert_refused(&answer, 409, Some(MERGE_DOCS), &format!("{rules}"));
        assert_eq!(tip(&alice, "main").await, before, "{rules}");
        assert_no_ref_events(&server, &format!("{rules}")).await;
    }
}

#[tokio::test]
async fn post_merges_reads_required_checks_on_the_merged_head_with_runs_and_statuses_together() {
    // Given a main that requires ci and a feature head whose ci status fails
    let server = server(&[on_main(&json!([required_checks(&["ci"], true)]))]).await;
    let alice = client(&server, ALICE_TOKEN);
    let head = tip(&alice, "feature").await;
    status(&alice, &head, "ci", "failure").await;
    // When it is merged
    let answer = merge_feature(&alice).await;
    // Then the failing check refuses the merge
    assert_refused(&answer, 409, Some(MERGE_DOCS), "failing");
    // When ci passes on the head
    status(&alice, &head, "ci", "success").await;
    // Then the merge goes through
    let answer = merge_feature(&alice).await;
    assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.json());
}

#[tokio::test]
async fn a_ref_write_refuses_each_broken_rule_with_422() {
    // Given the ref writes of git/refs that move develop, which starts at main's tip
    for (rules, method, path, body) in [
        (
            json!([{"type": "creation"}]),
            Method::POST,
            "git/refs",
            json!({"ref": "refs/heads/develop-2", "sha": "main"}),
        ),
        (
            json!([{"type": "deletion"}]),
            Method::DELETE,
            "git/refs/heads/develop",
            json!({}),
        ),
        (
            json!([{"type": "update"}]),
            Method::PATCH,
            "git/refs/heads/develop",
            json!({"sha": "feature"}),
        ),
        (
            json!([reviews_rule(0, false, false)]),
            Method::PATCH,
            "git/refs/heads/develop",
            json!({"sha": "feature"}),
        ),
        (
            json!([{"type": "required_signatures"}]),
            Method::PATCH,
            "git/refs/heads/develop",
            json!({"sha": "feature"}),
        ),
        (
            json!([required_checks(&["ci"], true)]),
            Method::PATCH,
            "git/refs/heads/develop",
            json!({"sha": "feature"}),
        ),
        (
            json!([required_checks(&["ci"], true)]),
            Method::POST,
            "git/refs",
            json!({"ref": "refs/heads/develop-2", "sha": "feature"}),
        ),
    ] {
        let server = server(&[ruleset("refs/heads/develop*", &json!([]), &rules)]).await;
        let alice = client(&server, ALICE_TOKEN);
        let mut body = body.clone();
        if let Some(branch) = body["sha"].as_str().map(str::to_owned) {
            body["sha"] = json!(tip(&alice, &branch).await);
        }
        let before = tip(&alice, "develop").await;
        deliveries(&server).await;
        // When the repository admin writes the ref
        let answer = alice
            .call_json(method.clone(), &format!("{REPO}/{path}"), &body)
            .await;
        // Then GitHub refuses with 422, develop stays and no ref event goes out
        let step = format!("{method} {path} {rules}");
        assert_refused(&answer, 422, None, &step);
        assert_eq!(tip(&alice, "develop").await, before, "{step}");
        let created = alice.get(&format!("{REPO}/git/ref/heads/develop-2")).await;
        assert_eq!(created.status, StatusCode::NOT_FOUND, "{step}");
        assert_no_ref_events(&server, &step).await;
    }
}

#[tokio::test]
async fn a_ref_write_refuses_a_force_push_and_a_merge_commit() {
    // Given a develop that forbids force pushes and merge commits
    let rules = json!([{"type": "non_fast_forward"}, {"type": "required_linear_history"}]);
    let server = server(&[ruleset("refs/heads/develop", &json!([]), &rules)]).await;
    let alice = client(&server, ALICE_TOKEN);
    let feature = tip(&alice, "feature").await;
    let develop = tip(&alice, "develop").await;
    let moved = alice
        .call_json(
            Method::PATCH,
            &format!("{REPO}/git/refs/heads/develop"),
            &json!({"sha": feature}),
        )
        .await;
    assert_eq!(moved.status, StatusCode::OK, "{}", moved.json());
    // When develop is forced back to its old commit
    let answer = alice
        .call_json(
            Method::PATCH,
            &format!("{REPO}/git/refs/heads/develop"),
            &json!({"sha": develop, "force": true}),
        )
        .await;
    // Then the force push is refused
    assert_refused(&answer, 422, None, "force");
    assert_eq!(tip(&alice, "develop").await, feature);
    // When main gets a merge commit and develop moves to it
    let merged = merge_feature(&alice).await;
    assert_eq!(merged.status, StatusCode::CREATED, "{}", merged.json());
    let answer = alice
        .call_json(
            Method::PATCH,
            &format!("{REPO}/git/refs/heads/develop"),
            &json!({"sha": merged.json()["sha"]}),
        )
        .await;
    // Then the merge commit is refused
    assert_refused(&answer, 422, None, "merge commit");
    assert_eq!(tip(&alice, "develop").await, feature);
}

#[tokio::test]
async fn graphql_branch_writes_refuse_broken_rules_as_unprocessable() {
    // Given a main that requires a pull request
    let server = server(&[on_main(&json!([reviews_rule(0, false, false)]))]).await;
    let alice = client(&server, ALICE_TOKEN);
    let main = tip(&alice, "main").await;
    let before = main.clone();
    // When createCommitOnBranch writes to main
    let answer = Graphql::new(alice.clone())
        .query(
            "mutation($input: CreateCommitOnBranchInput!) {createCommitOnBranch(input: $input) {commit {oid}}}",
            &json!({"input": {"branch": {"repositoryNameWithOwner": "acme/public", "branchName": "main"},
                "expectedHeadOid": main, "message": {"headline": "direct"},
                "fileChanges": {"additions": [{"path": "x.txt", "contents": "eAo="}]}}}),
        )
        .await
        .json();
    // Then the mutation fails as unprocessable with the violation, and main stays
    assert_eq!(
        answer["data"]["createCommitOnBranch"],
        Value::Null,
        "{answer}"
    );
    assert_eq!(answer["errors"][0]["type"], "UNPROCESSABLE", "{answer}");
    assert_eq!(tip(&alice, "main").await, before);
}

#[tokio::test]
async fn bypass_actors_skip_their_ruleset_by_mode() {
    let admins =
        |mode: &str| json!([{"actor_type": "RepositoryRole", "actor_id": 5, "bypass_mode": mode}]);
    // Given a main that forbids updates, which repository admins always bypass
    let rules = json!([{"type": "update"}]);
    let server = server(&[ruleset("~DEFAULT_BRANCH", &admins("always"), &rules)]).await;
    // When bob, who can only write, merges
    let answer = merge_feature(&client(&server, BOB_TOKEN)).await;
    // Then the rule holds for bob
    assert_refused(&answer, 409, Some(MERGE_DOCS), "bob");
    // When alice, an admin, merges
    let answer = merge_feature(&client(&server, ALICE_TOKEN)).await;
    // Then the admin bypasses it
    assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.json());

    // Given the same rule that admins bypass only for pull requests
    let server =
        server_with_pull(&[ruleset("~DEFAULT_BRANCH", &admins("pull_request"), &rules)]).await;
    let alice = client(&server, ALICE_TOKEN);
    // When alice merges outside a pull request
    let answer = merge_feature(&alice).await;
    // Then the rule holds
    assert_refused(&answer, 409, Some(MERGE_DOCS), "pull_request mode");
    // When alice merges the pull request
    let answer = alice
        .call_json(Method::PUT, &format!("{PULL}/merge"), &json!({}))
        .await;
    // Then the admin bypasses it
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
}

fn computed_at_once() -> Value {
    json!({"kind": "mergeability", "repository": "acme/public", "reads": 0})
}

async fn server_with_pull(extra: &[Value]) -> TestServer {
    let mut all = extra.to_vec();
    all.push(pull_request());
    server(&all).await
}

async fn merge_pull(client: &GoGithub) -> Answer {
    client
        .call_json(Method::PUT, &format!("{PULL}/merge"), &json!({}))
        .await
}

async fn approve(server: &TestServer, number: u64) {
    let answer = client(server, BOB_TOKEN)
        .post(
            &format!("{REPO}/pulls/{number}/reviews"),
            &json!({"event": "APPROVE", "body": "ok"}),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
}

async fn decision(client: &GoGithub) -> (Value, Value) {
    let pull = client.get(PULL).await.json();
    let answer = Graphql::new(client.clone())
        .query(
            "query($id: ID!) {node(id: $id) {... on PullRequest {reviewDecision}}}",
            &json!({"id": pull["node_id"]}),
        )
        .await
        .json();
    (
        pull["mergeable_state"].clone(),
        answer["data"]["node"]["reviewDecision"].clone(),
    )
}

async fn deliveries(server: &TestServer) -> Vec<Delivery> {
    let drained = server.admin(Method::POST, "hooks/drain", None).await;
    assert_eq!(drained.status, StatusCode::NO_CONTENT);
    server.receiver.received().await
}

#[tokio::test]
async fn a_pull_request_merge_refuses_missing_reviews_and_checks_with_405() {
    // Given a main that needs one approval and the ci check
    let rules = json!([
        reviews_rule(1, false, false),
        required_checks(&["ci"], true)
    ]);
    let server = server_with_pull(&[on_main(&rules)]).await;
    let alice = client(&server, ALICE_TOKEN);
    // When alice merges without either
    let answer = merge_pull(&alice).await;
    // Then GitHub refuses with 405
    assert_refused(&answer, 405, Some(PULL_MERGE_DOCS), "nothing");
    // When bob approves, the check still holds the merge
    approve(&server, 1).await;
    let answer = merge_pull(&alice).await;
    assert_refused(&answer, 405, Some(PULL_MERGE_DOCS), "approved only");
    // When ci passes on the head too
    status(&alice, &tip(&alice, "feature").await, "ci", "success").await;
    // Then the merge goes through
    let answer = merge_pull(&alice).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
}

#[tokio::test]
async fn a_push_that_changes_the_diff_dismisses_stale_approvals() {
    // Given a main that dismisses stale approvals, and bob's approval of the pull request
    let rules = on_main(&json!([reviews_rule(1, true, false)]));
    let server = server_with_pull(&[rules, computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    approve(&server, 1).await;
    let approved = alice.get(&format!("{PULL}/reviews")).await.json()[0].clone();
    assert_eq!(decision(&alice).await, (json!("clean"), json!("APPROVED")));
    deliveries(&server).await;
    // When alice pushes a commit with the same tree
    commit(&server, ALICE_ID, "feature", None);
    // Then the diff is the same and the approval stays
    assert_eq!(decision(&alice).await, (json!("clean"), json!("APPROVED")));
    // When alice pushes a commit that changes a file
    let head = commit(&server, ALICE_ID, "feature", Some("more.txt")).to_string();
    // Then the approval is dismissed and keeps its commit and time
    let review = alice.get(&format!("{PULL}/reviews")).await.json()[0].clone();
    assert_eq!(review["state"], "DISMISSED");
    assert_eq!(review["commit_id"], approved["commit_id"]);
    assert_eq!(review["submitted_at"], approved["submitted_at"]);
    assert_eq!(
        decision(&alice).await,
        (json!("blocked"), json!("REVIEW_REQUIRED"))
    );
    // Then the issue events record the dismissal by the pusher, as live GitHub does
    let events = alice.get(&format!("{REPO}/issues/1/events")).await.json();
    let event = events
        .as_array()
        .and_then(|all| all.iter().find(|e| e["event"] == "review_dismissed"))
        .cloned()
        .unwrap_or_else(|| panic!("no review_dismissed event: {events}"));
    assert_eq!(event["actor"]["login"], "alice");
    assert_eq!(event["commit_id"], Value::Null);
    assert_eq!(event["commit_url"], Value::Null);
    assert_eq!(event["performed_via_github_app"], Value::Null);
    assert!(
        event["node_id"]
            .as_str()
            .is_some_and(|n| n.starts_with("RDE_")),
        "{event}"
    );
    assert_eq!(
        event["dismissed_review"],
        json!({"state": "approved", "review_id": approved["id"], "dismissal_message": null,
               "dismissal_commit_id": head})
    );
    // Then a pull_request_review webhook tells of the dismissal
    let hooks: Vec<_> = deliveries(&server)
        .await
        .iter()
        .filter(|d| d.header("x-github-event") == "pull_request_review")
        .map(Delivery::json)
        .collect();
    assert_eq!(hooks.len(), 1, "{hooks:?}");
    assert_eq!(hooks[0]["action"], "dismissed");
    assert_eq!(hooks[0]["review"]["state"], "dismissed");
    assert_eq!(hooks[0]["review"]["id"], approved["id"]);
    assert_eq!(hooks[0]["sender"]["login"], "alice");
}

#[tokio::test]
async fn the_last_push_needs_an_approval_from_someone_else() {
    // Given a main that needs the last push approved, and bob's approval
    let rules = on_main(&json!([reviews_rule(1, false, true)]));
    let server = server_with_pull(&[rules, computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    approve(&server, 1).await;
    assert_eq!(decision(&alice).await, (json!("clean"), json!("APPROVED")));
    // When alice pushes a change
    commit(&server, ALICE_ID, "feature", Some("more.txt"));
    // Then the push waits for a new approval
    assert_eq!(
        decision(&alice).await,
        (json!("blocked"), json!("REVIEW_REQUIRED"))
    );
    assert_refused(
        &merge_pull(&alice).await,
        405,
        Some(PULL_MERGE_DOCS),
        "alice",
    );
    // When bob approves again
    approve(&server, 1).await;
    // Then the merge state is clean
    assert_eq!(decision(&alice).await, (json!("clean"), json!("APPROVED")));
    // When bob pushes and then approves that push
    commit(&server, BOB_ID, "feature", Some("bob.txt"));
    approve(&server, 1).await;
    // Then the last pusher's own approval does not count
    assert_eq!(
        decision(&alice).await,
        (json!("blocked"), json!("REVIEW_REQUIRED"))
    );
}

fn branch_at(server: &TestServer, name: &str, at: ObjectId) {
    ref_at(server, &format!("refs/heads/{name}"), at);
}

fn ref_at(server: &TestServer, name: &str, at: ObjectId) {
    let services = server.server.services();
    services
        .store
        .update(|tx| {
            Ok(services.git.update_ref(
                tx,
                PUBLIC_REPO_ID,
                ALICE_ID,
                name,
                None,
                Some(at),
                false,
            )?)
        })
        .unwrap_or_else(|e| panic!("create {name}: {e:?}"));
}

async fn branch_tip(client: &GoGithub, branch: &str) -> ObjectId {
    let sha = tip(client, branch).await;
    sha.parse()
        .unwrap_or_else(|e| panic!("tip {sha} of {branch}: {e:?}"))
}

fn dismissing_rules_everywhere() -> [Value; 2] {
    [
        ruleset("~ALL", &json!([]), &json!([reviews_rule(0, true, false)])),
        computed_at_once(),
    ]
}

async fn retarget(client: &GoGithub, base: &str) {
    let answer = client
        .call_json(Method::PATCH, PULL, &json!({"base": base}))
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
}

async fn review_states(client: &GoGithub, number: u64) -> Vec<Value> {
    let reviews = client
        .get(&format!("{REPO}/pulls/{number}/reviews"))
        .await
        .json();
    let all = reviews
        .as_array()
        .unwrap_or_else(|| panic!("invalid reviews: {reviews}"));
    all.iter().map(|r| r["state"].clone()).collect()
}

async fn dismissals(client: &GoGithub, number: u64) -> Vec<Value> {
    let events = client
        .get(&format!("{REPO}/issues/{number}/events"))
        .await
        .json();
    let all = events
        .as_array()
        .unwrap_or_else(|| panic!("invalid events: {events}"));
    all.iter()
        .filter(|e| e["event"] == "review_dismissed")
        .cloned()
        .collect()
}

#[tokio::test]
async fn a_base_change_that_adds_changes_dismisses_stale_approvals() {
    // Given a feature of two commits, a first branch at its first commit, bob's approval, and
    // test merges that wait for reads, so that a base change finds no new test merge
    let rules = ruleset("~ALL", &json!([]), &json!([reviews_rule(0, true, false)]));
    let server = server_with_pull(&[rules]).await;
    let alice = client(&server, ALICE_TOKEN);
    let bob = client(&server, BOB_TOKEN);
    branch_at(&server, "first", branch_tip(&alice, "feature").await);
    let head = commit(&server, ALICE_ID, "feature", Some("more.txt")).to_string();
    approve(&server, 1).await;
    let approved = alice.get(&format!("{PULL}/reviews")).await.json()[0].clone();
    deliveries(&server).await;
    // When bob moves the base to first, so the diff only loses the first commit
    retarget(&bob, "first").await;
    // Then no new change came in and the approval stays
    assert_eq!(review_states(&alice, 1).await, [json!("APPROVED")]);
    // When bob moves the base back to main, so the diff gains the first commit
    retarget(&bob, "main").await;
    // Then the approval is dismissed by bob, as a push that adds changes dismisses it
    assert_eq!(review_states(&alice, 1).await, [json!("DISMISSED")]);
    let events = dismissals(&alice, 1).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["actor"]["login"], "bob");
    assert_eq!(
        events[0]["dismissed_review"],
        json!({"state": "approved", "review_id": approved["id"], "dismissal_message": null,
               "dismissal_commit_id": head})
    );
    let hooks: Vec<_> = deliveries(&server)
        .await
        .iter()
        .filter(|d| d.header("x-github-event") == "pull_request_review")
        .map(Delivery::json)
        .collect();
    assert_eq!(hooks.len(), 1, "{hooks:?}");
    assert_eq!(hooks[0]["action"], "dismissed");
    assert_eq!(hooks[0]["review"]["id"], approved["id"]);
    assert_eq!(hooks[0]["sender"]["login"], "bob");
}

/// Opens pull request 2 from topic, one commit past main's tip after main.txt, and returns
/// main's tip before main.txt.
async fn topic_pull(server: &TestServer) -> ObjectId {
    let alice = client(server, ALICE_TOKEN);
    let older = branch_tip(&alice, "main").await;
    commit(server, ALICE_ID, "main", Some("main.txt"));
    branch_at(server, "topic", branch_tip(&alice, "main").await);
    commit(server, ALICE_ID, "topic", Some("topic.txt"));
    open_topic_pull(&alice).await;
    older
}

async fn open_topic_pull(alice: &GoGithub) {
    let opened = alice
        .post(
            &format!("{REPO}/pulls"),
            &json!({"title": "topic", "head": "topic", "base": "main"}),
        )
        .await;
    assert_eq!(opened.status, StatusCode::CREATED, "{}", opened.json());
}

async fn set_topic_pull(client: &GoGithub, change: &Value) {
    let answer = client
        .call_json(Method::PATCH, &format!("{REPO}/pulls/2"), change)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
}

async fn topic_decision(client: &GoGithub) -> Value {
    let pull = client.get(&format!("{REPO}/pulls/2")).await.json();
    let answer = Graphql::new(client.clone())
        .query(
            "query($id: ID!) {node(id: $id) {... on PullRequest {reviewDecision}}}",
            &json!({"id": pull["node_id"]}),
        )
        .await
        .json();
    answer["data"]["node"]["reviewDecision"].clone()
}

#[tokio::test]
async fn a_base_force_push_that_adds_changes_dismisses_stale_approvals() {
    // Given a pull request from topic, one commit past main's tip, which bob approved
    let server = server_with_pull(&dismissing_rules_everywhere()).await;
    let alice = client(&server, ALICE_TOKEN);
    let older = topic_pull(&server).await;
    approve(&server, 2).await;

    // When main is force-pushed back before the commit that topic grew from
    force_branch(&server, "main", older);

    // Then main.txt comes into the diff and the approval is dismissed
    assert_eq!(review_states(&alice, 2).await, [json!("DISMISSED")]);
}

#[tokio::test]
async fn every_read_of_the_diff_of_an_open_pull_request_follows_a_base_force_push() {
    // Given an open pull request from topic, one commit past main's tip after main.txt
    let server = server_with_pull(&[]).await;
    let alice = client(&server, ALICE_TOKEN);
    let older = topic_pull(&server).await;
    let grown_from = tip(&alice, "main").await;

    // When main is force-pushed back before the commit that topic grew from
    force_branch(&server, "main", older);

    // Then the files are what a merge would now change, main.txt and topic.txt, as GitHub's
    // three-dot diff starts from the merge base of both branches (the branches reference of the
    // pull request docs)
    let files = alice.get(&format!("{REPO}/pulls/2/files")).await.json();
    let names: Vec<_> = files
        .as_array()
        .unwrap_or_else(|| panic!("invalid files: {files}"))
        .iter()
        .map(|file| file["filename"].clone())
        .collect();
    assert_eq!(names, [json!("main.txt"), json!("topic.txt")]);

    // Then the diff and the patch of the pull request hold main.txt too
    for media in [
        "application/vnd.github.diff",
        "application/vnd.github.patch",
    ] {
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::ACCEPT, http::HeaderValue::from_static(media));
        let answer = alice
            .call_headers(Method::GET, &format!("{REPO}/pulls/2"), headers)
            .await;
        assert_eq!(answer.status, StatusCode::OK, "{media}");
        let text = String::from_utf8_lossy(&answer.body);
        assert!(
            text.contains("diff --git a/main.txt b/main.txt"),
            "{media}: {text}"
        );
    }

    // Then a search for the commit that topic grew from finds the pull request, as that commit
    // is now one of its commits
    let found = alice
        .get(&format!(
            "search/issues?q={grown_from}+repo:acme/public+is:pr"
        ))
        .await
        .json();
    assert_eq!(found["total_count"], 1, "{found}");
}

#[tokio::test]
async fn the_files_and_the_text_diff_start_from_a_base_that_shares_no_history() {
    // Given an open pull request from topic, and a main force-pushed to a commit with no parent
    let server = server_with_pull(&[]).await;
    let alice = client(&server, ALICE_TOKEN);
    topic_pull(&server).await;
    let root = commit_changes(&server, ALICE_ID, "root", &[write("root.txt", "root\n")]);
    force_branch(&server, "main", root);

    // Then the files and the diff both remove root.txt, the one change from the tree of main,
    // and the removed file links to the commit of main that holds it
    let files = alice.get(&format!("{REPO}/pulls/2/files")).await.json();
    let removed: Vec<_> = files
        .as_array()
        .unwrap_or_else(|| panic!("invalid files: {files}"))
        .iter()
        .filter(|file| file["status"] == "removed")
        .collect();
    assert_eq!(removed.len(), 1, "{files}");
    assert_eq!(removed[0]["filename"], "root.txt");
    let raw = removed[0]["raw_url"].as_str().unwrap_or_default();
    assert!(raw.contains(&root.to_string()), "{raw}");
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::ACCEPT,
        http::HeaderValue::from_static("application/vnd.github.diff"),
    );
    let answer = alice
        .call_headers(Method::GET, &format!("{REPO}/pulls/2"), headers)
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let text = String::from_utf8_lossy(&answer.body);
    assert!(text.contains("diff --git a/root.txt b/root.txt"), "{text}");
}

#[tokio::test]
async fn a_base_force_push_between_trees_that_share_no_history_with_the_head_dismisses_approvals() {
    // Given a rule that dismisses stale approvals, a pull request from topic, a main force-pushed
    // to a commit with no parent, and bob's approval
    let server = server_with_pull(&dismissing_rules_everywhere()).await;
    let alice = client(&server, ALICE_TOKEN);
    topic_pull(&server).await;
    let first = commit_changes(&server, ALICE_ID, "first", &[write("root.txt", "first\n")]);
    force_branch(&server, "main", first);
    approve(&server, 2).await;

    // When main is force-pushed to another commit with no parent and another tree
    let second = commit_changes(
        &server,
        ALICE_ID,
        "second",
        &[write("root.txt", "second\n")],
    );
    force_branch(&server, "main", second);

    // Then the diff starts from another tree and the approval is dismissed
    assert_eq!(review_states(&alice, 2).await, [json!("DISMISSED")]);
}

#[tokio::test]
async fn a_merge_of_the_base_that_keeps_the_patch_leaves_the_last_pusher() {
    // Given a main that needs one approval of the last push, and alice's pull request from topic
    let rules = on_main(&json!([reviews_rule(1, false, true)]));
    let server = server_with_pull(&[rules, computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    topic_pull(&server).await;

    // When main gains later.txt, bob merges main into topic, which moves both trees and keeps
    // the patch, and bob approves
    commit(&server, ALICE_ID, "main", Some("later.txt"));
    let merged = client(&server, BOB_TOKEN)
        .post(
            &format!("{REPO}/merges"),
            &json!({"base": "topic", "head": "main"}),
        )
        .await;
    assert_eq!(merged.status, StatusCode::CREATED, "{}", merged.json());
    approve(&server, 2).await;

    // Then alice made the last push that changed the diff, so the approval of bob counts
    assert_eq!(topic_decision(&alice).await, json!("APPROVED"));
}

#[tokio::test]
async fn a_merge_of_a_base_that_edits_another_line_of_a_shown_file_leaves_the_last_pusher() {
    // Given a main that needs one approval of the last push, x.txt with eight lines on main,
    // and alice's pull request from topic that changes line 1 of x.txt
    let rules = on_main(&json!([reviews_rule(1, false, true)]));
    let server = server_with_pull(&[rules, computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    let lines = "a\nb\nc\nd\ne\nf\ng\nh\n";
    commit_changes(&server, ALICE_ID, "main", &[write("x.txt", lines)]);
    branch_at(&server, "topic", branch_tip(&alice, "main").await);
    commit_changes(
        &server,
        ALICE_ID,
        "topic",
        &[write("x.txt", &lines.replace('a', "A"))],
    );
    open_topic_pull(&alice).await;

    // When main changes line 8, bob pushes to topic a merge of main whose x.txt holds both
    // changes, and bob approves
    commit_changes(
        &server,
        ALICE_ID,
        "main",
        &[write("x.txt", &lines.replace('h', "H"))],
    );
    branch_at(&server, "both", branch_tip(&alice, "main").await);
    commit_changes(
        &server,
        BOB_ID,
        "both",
        &[write("x.txt", &lines.replace('a', "A").replace('h', "H"))],
    );
    commit_tree_of(&server, BOB_ID, "topic", "both", &["topic", "main"]);
    approve(&server, 2).await;

    // Then the hunk of x.txt is the same, so alice made the last push that changed the diff
    // and the approval of bob counts
    assert_eq!(topic_decision(&alice).await, json!("APPROVED"));
}

#[tokio::test]
async fn a_merge_of_a_base_that_renames_a_shown_file_leaves_the_last_pusher() {
    // Given a main that needs one approval of the last push, x.txt on main, and alice's pull
    // request from topic that edits x.txt
    let rules = on_main(&json!([reviews_rule(1, false, true)]));
    let server = server_with_pull(&[rules, computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    let lines = "a\nb\nc\n";
    commit_changes(&server, ALICE_ID, "main", &[write("x.txt", lines)]);
    branch_at(&server, "topic", branch_tip(&alice, "main").await);
    commit_changes(
        &server,
        ALICE_ID,
        "topic",
        &[write("x.txt", &lines.replace('a', "A"))],
    );
    open_topic_pull(&alice).await;

    // When main renames x.txt to y.txt, bob merges main into topic, which carries the edit to
    // y.txt, and bob approves
    commit_changes(
        &server,
        ALICE_ID,
        "main",
        &[
            FileChange::Delete {
                path: "x.txt".to_owned(),
            },
            write("y.txt", lines),
        ],
    );
    let merged = client(&server, BOB_TOKEN)
        .post(
            &format!("{REPO}/merges"),
            &json!({"base": "topic", "head": "main"}),
        )
        .await;
    assert_eq!(merged.status, StatusCode::CREATED, "{}", merged.json());
    approve(&server, 2).await;

    // Then the diff shows the edit in y.txt, the merge resolved nothing, so alice made the last
    // push and the approval of bob counts
    let files = alice.get(&format!("{REPO}/pulls/2/files")).await.json();
    let shown: Vec<_> = files
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| (&f["filename"], &f["status"], &f["changes"]))
        .collect();
    assert_eq!(shown, [(&json!("y.txt"), &json!("modified"), &json!(2))]);
    assert_eq!(topic_decision(&alice).await, json!("APPROVED"));
}

async fn twin_renames(server: &TestServer, alice: &GoGithub) {
    let lines = "a\nb\nc\n";
    let to_c = |from: &str, edited: &str, text: &str| {
        [
            FileChange::Delete {
                path: from.to_owned(),
            },
            write("c.txt", lines),
            write(edited, text),
        ]
    };
    commit_changes(
        server,
        ALICE_ID,
        "main",
        &[write("a.txt", lines), write("b.txt", lines)],
    );
    branch_at(server, "topic", branch_tip(alice, "main").await);
    commit_changes(
        server,
        ALICE_ID,
        "topic",
        &to_c("a.txt", "b.txt", &lines.replace('c', "C")),
    );
    open_topic_pull(alice).await;
    commit_changes(
        server,
        ALICE_ID,
        "main",
        &to_c("b.txt", "a.txt", &lines.replace('a', "A")),
    );
}

async fn merge_into(client: &GoGithub, base: &str, head: &str) -> Value {
    let merged = client
        .post(
            &format!("{REPO}/merges"),
            &json!({"base": base, "head": head}),
        )
        .await;
    assert_eq!(merged.status, StatusCode::CREATED, "{}", merged.json());
    merged.json()
}

#[tokio::test]
async fn a_merge_of_a_base_that_renames_a_twin_of_a_renamed_file_to_the_same_path_leaves_the_last_pusher()
 {
    // Given a main that needs one approval of the last push, a.txt and b.txt with the same text
    // on main, alice's pull request from topic that renames a.txt to c.txt and edits b.txt, and
    // a main that then renames b.txt to c.txt and edits a.txt
    let rules = on_main(&json!([reviews_rule(1, false, true)]));
    let server = server_with_pull(&[rules, computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    twin_renames(&server, &alice).await;

    // When bob merges main into topic, which keeps the rename of topic with the edit of main as
    // git does, and bob approves
    merge_into(&client(&server, BOB_TOKEN), "topic", "main").await;
    approve(&server, 2).await;

    // Then the merge resolved nothing, so alice made the last push and the approval of bob
    // counts
    assert_eq!(topic_decision(&alice).await, json!("APPROVED"));
}

#[tokio::test]
async fn a_merge_of_the_base_with_the_tree_of_the_other_merge_order_makes_a_new_last_pusher() {
    // Given the twin renames of topic and main, where git's merge with topic first keeps the
    // rename of topic and the merge with main first keeps the rename of main
    let rules = on_main(&json!([reviews_rule(1, false, true)]));
    let server = server_with_pull(&[rules, computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    let bob = client(&server, BOB_TOKEN);
    twin_renames(&server, &alice).await;
    let (topic, main) = (tip(&alice, "topic").await, tip(&alice, "main").await);
    branch_at(&server, "topic-first", branch_tip(&alice, "topic").await);
    branch_at(&server, "main-first", branch_tip(&alice, "main").await);
    let topic_first = merge_into(&bob, "topic-first", "main").await;
    let main_first = merge_into(&bob, "main-first", "topic").await;
    let tree = &main_first["commit"]["tree"]["sha"];
    assert_ne!(&topic_first["commit"]["tree"]["sha"], tree);

    // When bob pushes to topic a merge with topic as its first parent and main as its second,
    // whose tree is the merge with main first, and bob approves
    let commit = bob
        .post(
            &format!("{REPO}/git/commits"),
            &json!({"message": "merge main", "tree": tree, "parents": [topic, main]}),
        )
        .await;
    assert_eq!(commit.status, StatusCode::CREATED, "{}", commit.json());
    let pushed = bob
        .call_json(
            Method::PATCH,
            &format!("{REPO}/git/refs/heads/topic"),
            &json!({"sha": commit.json()["sha"]}),
        )
        .await;
    assert_eq!(pushed.status, StatusCode::OK, "{}", pushed.json());
    approve(&server, 2).await;

    // Then the merge changed what git's merge of its parents gives, so bob made the last push
    // and the approval of bob does not count
    assert_eq!(topic_decision(&alice).await, json!("REVIEW_REQUIRED"));
}

#[tokio::test]
async fn a_push_that_moves_an_edit_to_an_identical_block_makes_a_new_last_pusher() {
    // Given a main that needs one approval of the last push, x.txt on main with one block of
    // lines twice, and alice's pull request from topic that edits the first block
    let rules = on_main(&json!([reviews_rule(1, false, true)]));
    let server = server_with_pull(&[rules, computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    let block = "p\nq\nr\ns\nt\nu\nv\n";
    let edited = block.replace('s', "S");
    commit_changes(
        &server,
        ALICE_ID,
        "main",
        &[write("x.txt", &block.repeat(2))],
    );
    branch_at(&server, "topic", branch_tip(&alice, "main").await);
    commit_changes(
        &server,
        ALICE_ID,
        "topic",
        &[write("x.txt", &format!("{edited}{block}"))],
    );
    open_topic_pull(&alice).await;

    // When bob pushes a commit that moves the edit to the second block, and approves
    commit_changes(
        &server,
        BOB_ID,
        "topic",
        &[write("x.txt", &format!("{block}{edited}"))],
    );
    approve(&server, 2).await;

    // Then the diff changed in the push of bob, so bob made the last push and the approval of
    // bob does not count
    assert_eq!(topic_decision(&alice).await, json!("REVIEW_REQUIRED"));
}

#[tokio::test]
async fn a_push_that_keeps_the_diff_before_the_last_push_rule_leaves_the_last_pusher() {
    // Given bob's change to the head and then alice's push of a commit with the same tree, both
    // before main needs an approval of the last push
    let server = server_with_pull(&[computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    commit(&server, BOB_ID, "feature", Some("bob.txt"));
    commit(&server, ALICE_ID, "feature", None);
    let mut rule = on_main(&json!([reviews_rule(1, false, true)]));
    rule.as_object_mut().map(|fields| fields.remove("kind"));
    let created = server.admin(Method::POST, "ruleset", Some(&rule)).await;
    assert_eq!(created.status, StatusCode::CREATED);

    // When bob approves
    approve(&server, 1).await;

    // Then bob made the last push that changed the diff, so the approval of bob does not count
    assert_eq!(
        decision(&alice).await,
        (json!("blocked"), json!("REVIEW_REQUIRED"))
    );
}

async fn thread_on_the_first_commit_of_topic(server: &TestServer) -> ObjectId {
    let alice = client(server, ALICE_TOKEN);
    let bob = client(server, BOB_TOKEN);
    topic_pull(server).await;
    let first = branch_tip(&alice, "topic").await;
    commit(server, ALICE_ID, "topic", Some("more.txt"));
    let comment = json!({"body": "here", "commit_id": tip(&alice, "topic").await,
                         "path": "topic.txt", "line": 1, "side": "RIGHT"});
    let made = bob
        .post(&format!("{REPO}/pulls/2/comments"), &comment)
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.json());
    first
}

#[tokio::test]
async fn a_base_push_that_takes_in_the_line_of_a_thread_outdates_it() {
    // Given a pull request from topic two commits past main, and bob's thread on topic.txt,
    // which the first commit of topic adds
    let server = server_with_pull(&[]).await;
    let first = thread_on_the_first_commit_of_topic(&server).await;

    // When main moves to the first commit of topic, so topic.txt leaves the changes
    force_branch(&server, "main", first);

    // Then the thread is outdated, as GitHub's docs on a base change say a comment is outdated
    // when its line is no longer part of the changes
    topic_thread_is_outdated(&client(&server, ALICE_TOKEN)).await;
}

#[tokio::test]
async fn a_base_change_that_takes_in_the_line_of_a_thread_outdates_it() {
    // Given a pull request from topic two commits past main, bob's thread on topic.txt, which
    // the first commit of topic adds, and a branch at that first commit
    let server = server_with_pull(&[]).await;
    let first = thread_on_the_first_commit_of_topic(&server).await;
    branch_at(&server, "first", first);

    // When alice moves the base to that branch, so topic.txt leaves the changes
    set_topic_pull(&client(&server, ALICE_TOKEN), &json!({"base": "first"})).await;

    // Then the thread is outdated, as for a base push
    topic_thread_is_outdated(&client(&server, ALICE_TOKEN)).await;
}

async fn thread_on_removed_line(server: &TestServer, path: &str, line: u64) {
    let alice = client(server, ALICE_TOKEN);
    open_topic_pull(&alice).await;
    let comment = json!({"body": "here", "commit_id": tip(&alice, "topic").await,
                         "path": path, "line": line, "side": "LEFT"});
    let made = client(server, BOB_TOKEN)
        .post(&format!("{REPO}/pulls/2/comments"), &comment)
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.json());
}

#[tokio::test]
async fn a_base_push_that_takes_in_a_removed_line_outdates_its_thread() {
    // Given a pull request from topic, whose first commit removes main.txt, and bob's thread on
    // the removed line of main.txt
    let server = server_with_pull(&[]).await;
    let alice = client(&server, ALICE_TOKEN);
    commit(&server, ALICE_ID, "main", Some("main.txt"));
    branch_at(&server, "topic", branch_tip(&alice, "main").await);
    let removal = FileChange::Delete {
        path: "main.txt".into(),
    };
    let removed = commit_changes(&server, ALICE_ID, "topic", &[removal]);
    commit_changes(&server, ALICE_ID, "topic", &[write("topic.txt", "topic\n")]);
    thread_on_removed_line(&server, "main.txt", 1).await;

    // When main moves to the commit that removes main.txt, so the removal leaves the changes
    force_branch(&server, "main", removed);

    // Then the thread is outdated, as a thread on an added line is
    topic_thread_is_outdated(&alice).await;
}

#[tokio::test]
async fn a_base_push_onto_a_base_that_shares_no_history_outdates_a_thread_whose_line_it_takes_in() {
    // Given a pull request from topic, bob's thread on topic.txt, and a main force-pushed to a
    // commit with no parent, so the changes start from the tip of main and still add topic.txt
    let server = server_with_pull(&[]).await;
    let alice = client(&server, ALICE_TOKEN);
    thread_on_the_first_commit_of_topic(&server).await;
    let root = commit_changes(&server, ALICE_ID, "root", &[write("root.txt", "root\n")]);
    force_branch(&server, "main", root);
    let comments = alice.get(&format!("{REPO}/pulls/2/comments")).await.json();
    assert_eq!(comments[0]["line"], 1, "{comments}");

    // When alice pushes a commit onto main that writes topic.txt as topic holds it
    commit_changes(&server, ALICE_ID, "main", &[write("topic.txt", "change\n")]);

    // Then topic.txt left the changes, so the thread is outdated
    topic_thread_is_outdated(&alice).await;
}

#[tokio::test]
async fn a_base_change_keeps_a_thread_on_its_removed_line() {
    // Given main with x.txt of four lines, other one commit past main that adds a first line,
    // topic one commit past other that removes the last line, a pull request from topic into
    // main, and bob's thread on that removed line 4
    let server = server_with_pull(&[]).await;
    let alice = client(&server, ALICE_TOKEN);
    commit_changes(&server, ALICE_ID, "main", &[write("x.txt", "a\nb\nc\nd\n")]);
    branch_at(&server, "other", branch_tip(&alice, "main").await);
    commit_changes(
        &server,
        ALICE_ID,
        "other",
        &[write("x.txt", "z\na\nb\nc\nd\n")],
    );
    branch_at(&server, "topic", branch_tip(&alice, "other").await);
    commit_changes(
        &server,
        ALICE_ID,
        "topic",
        &[write("x.txt", "z\na\nb\nc\n")],
    );
    thread_on_removed_line(&server, "x.txt", 4).await;

    // When alice moves the base to other, where the removed line is line 5
    set_topic_pull(&alice, &json!({"base": "other"})).await;

    // Then the thread follows the removed line to line 5 and stays current
    let comments = alice.get(&format!("{REPO}/pulls/2/comments")).await.json();
    assert_eq!(comments[0]["line"], 5, "{comments}");
    assert_eq!(comments[0]["side"], "LEFT", "{comments}");
    let threads = Graphql::new(alice.clone())
        .query(
            "query { repository(owner: \"acme\", name: \"public\") { pullRequest(number: 2) {
               reviewThreads(first: 10) { nodes { isOutdated line } } } } }",
            &json!({}),
        )
        .await
        .json();
    assert_eq!(
        threads["data"]["repository"]["pullRequest"]["reviewThreads"]["nodes"],
        json!([{"isOutdated": false, "line": 5}])
    );
}

#[tokio::test]
async fn a_base_change_that_renames_the_file_of_a_removed_line_keeps_its_thread() {
    // Given main with a.txt, other one commit past main that renames a.txt to b.txt, topic one
    // commit past other that removes the last line of b.txt, a pull request from topic into
    // main, which removes a.txt and adds b.txt, and bob's thread on the removed line 4 of a.txt
    let server = server_with_pull(&[]).await;
    let alice = client(&server, ALICE_TOKEN);
    commit_changes(&server, ALICE_ID, "main", &[write("a.txt", "a\nb\nc\nd\n")]);
    branch_at(&server, "other", branch_tip(&alice, "main").await);
    let rename = [
        FileChange::Delete {
            path: "a.txt".into(),
        },
        write("b.txt", "a\nb\nc\nd\n"),
    ];
    commit_changes(&server, ALICE_ID, "other", &rename);
    branch_at(&server, "topic", branch_tip(&alice, "other").await);
    commit_changes(&server, ALICE_ID, "topic", &[write("b.txt", "a\nb\nc\n")]);
    thread_on_removed_line(&server, "a.txt", 4).await;

    // When alice moves the base to other, where the removed line is line 4 of b.txt
    set_topic_pull(&alice, &json!({"base": "other"})).await;

    // Then the thread follows the line into b.txt and stays current
    let comments = alice.get(&format!("{REPO}/pulls/2/comments")).await.json();
    assert_eq!(comments[0]["path"], "b.txt", "{comments}");
    assert_eq!(comments[0]["line"], 4, "{comments}");
    assert_eq!(comments[0]["side"], "LEFT", "{comments}");
    let threads = Graphql::new(alice.clone())
        .query(
            "query { repository(owner: \"acme\", name: \"public\") { pullRequest(number: 2) {
               reviewThreads(first: 10) { nodes { isOutdated line path } } } } }",
            &json!({}),
        )
        .await
        .json();
    assert_eq!(
        threads["data"]["repository"]["pullRequest"]["reviewThreads"]["nodes"],
        json!([{"isOutdated": false, "line": 4, "path": "b.txt"}])
    );
}

#[tokio::test]
async fn a_head_rename_keeps_a_thread_on_a_removed_line_where_the_diff_shows_it() {
    // Given main with a.txt, a pull request from topic whose commit changes the last three
    // lines of a.txt, and bob's thread on the removed line 4 of a.txt
    let server = server_with_pull(&[]).await;
    let alice = client(&server, ALICE_TOKEN);
    commit_changes(&server, ALICE_ID, "main", &[write("a.txt", "a\nb\nc\nd\n")]);
    branch_at(&server, "topic", branch_tip(&alice, "main").await);
    commit_changes(
        &server,
        ALICE_ID,
        "topic",
        &[write("a.txt", "a\nX\nY\nZ\n")],
    );
    thread_on_removed_line(&server, "a.txt", 4).await;

    // When alice pushes a rename of a.txt to b.txt, after which the diff removes a.txt, with
    // its line 4, and adds a b.txt too unlike a.txt to be its rename
    let rename = [
        FileChange::Delete {
            path: "a.txt".into(),
        },
        write("b.txt", "a\nX\nY\nZ\n"),
    ];
    commit_changes(&server, ALICE_ID, "topic", &rename);

    // Then the thread stays on line 4 of a.txt and is current
    let comments = alice.get(&format!("{REPO}/pulls/2/comments")).await.json();
    assert_eq!(comments[0]["path"], "a.txt", "{comments}");
    assert_eq!(comments[0]["line"], 4, "{comments}");
    let threads = Graphql::new(alice.clone())
        .query(
            "query { repository(owner: \"acme\", name: \"public\") { pullRequest(number: 2) {
               reviewThreads(first: 10) { nodes { isOutdated line path } } } } }",
            &json!({}),
        )
        .await
        .json();
    assert_eq!(
        threads["data"]["repository"]["pullRequest"]["reviewThreads"]["nodes"],
        json!([{"isOutdated": false, "line": 4, "path": "a.txt"}])
    );
}

#[tokio::test]
async fn a_push_that_makes_the_file_of_a_thread_binary_outdates_it() {
    // Given a pull request from topic, and bob's thread on line 1 of topic.txt
    let server = server_with_pull(&[]).await;
    thread_on_the_first_commit_of_topic(&server).await;

    // When alice pushes topic.txt as a binary file, which the diff shows without lines
    commit_changes(
        &server,
        ALICE_ID,
        "topic",
        &[write("topic.txt", "\0binary\n")],
    );

    // Then the line of the thread is no longer in the diff, and the thread is outdated
    topic_thread_is_outdated(&client(&server, ALICE_TOKEN)).await;
}

async fn topic_thread_is_outdated(alice: &GoGithub) {
    let comments = alice.get(&format!("{REPO}/pulls/2/comments")).await.json();
    assert_eq!(comments[0]["line"], Value::Null, "{comments}");
    assert_eq!(comments[0]["position"], Value::Null, "{comments}");
    let threads = Graphql::new(alice.clone())
        .query(
            "query { repository(owner: \"acme\", name: \"public\") { pullRequest(number: 2) {
               reviewThreads(first: 10) { nodes { isOutdated line } } } } }",
            &json!({}),
        )
        .await
        .json();
    assert_eq!(
        threads["data"]["repository"]["pullRequest"]["reviewThreads"]["nodes"],
        json!([{"isOutdated": true, "line": null}])
    );
}

#[tokio::test]
async fn a_reopen_after_main_takes_a_commit_of_topic_and_a_push_of_the_same_tree_keeps_approvals() {
    // Given a rule that dismisses stale approvals, and a pull request from topic two commits
    // past main, which bob approved and alice then closed
    let server = server_with_pull(&dismissing_rules_everywhere()).await;
    let alice = client(&server, ALICE_TOKEN);
    topic_pull(&server).await;
    let first = branch_tip(&alice, "topic").await;
    commit(&server, ALICE_ID, "topic", Some("more.txt"));
    approve(&server, 2).await;
    set_topic_pull(&alice, &json!({"state": "closed"})).await;

    // When main moves to the first commit of topic, so the merge base moves forward, alice
    // pushes a commit with the same tree to topic, and alice reopens the pull request
    force_branch(&server, "main", first);
    commit(&server, ALICE_ID, "topic", None);
    set_topic_pull(&alice, &json!({"state": "open"})).await;

    // Then no new change came in and the approval stays
    assert_eq!(review_states(&alice, 2).await, [json!("APPROVED")]);
}

#[tokio::test]
async fn a_reopen_after_a_base_force_push_that_adds_changes_dismisses_stale_approvals() {
    // Given a pull request from topic, which bob approved and alice then closed
    let server = server_with_pull(&dismissing_rules_everywhere()).await;
    let alice = client(&server, ALICE_TOKEN);
    let older = topic_pull(&server).await;
    approve(&server, 2).await;
    set_topic_pull(&alice, &json!({"state": "closed"})).await;

    // When main is force-pushed back before the commit that topic grew from, and alice reopens
    // the pull request with its head where it was
    force_branch(&server, "main", older);
    set_topic_pull(&alice, &json!({"state": "open"})).await;

    // Then main.txt is in the diff of the reopened pull request and the approval is dismissed
    assert_eq!(review_states(&alice, 2).await, [json!("DISMISSED")]);
}

#[tokio::test]
async fn a_reopen_after_a_base_force_push_and_a_push_of_the_same_tree_needs_a_fresh_approval() {
    // Given a rule on every branch that needs one approval of the last push and keeps stale
    // approvals, and a pull request from topic, which bob approved and alice then closed
    let rules = ruleset("~ALL", &json!([]), &json!([reviews_rule(1, false, true)]));
    let server = server_with_pull(&[rules, computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    let older = topic_pull(&server).await;
    approve(&server, 2).await;
    set_topic_pull(&alice, &json!({"state": "closed"})).await;

    // When main is force-pushed back before the commit that topic grew from, alice pushes a
    // commit with the same tree to topic, and alice reopens the pull request
    force_branch(&server, "main", older);
    commit(&server, ALICE_ID, "topic", None);
    set_topic_pull(&alice, &json!({"state": "open"})).await;

    // Then main.txt is in the diff and the approval no longer counts for the last push
    assert_eq!(review_states(&alice, 2).await, [json!("APPROVED")]);
    assert_eq!(topic_decision(&alice).await, json!("REVIEW_REQUIRED"));
}

fn commit_keeping_tree(server: &TestServer, sender: i64, branch: &str, parents: &[&str]) {
    commit_tree_of(server, sender, branch, branch, parents);
}

fn commit_tree_of(server: &TestServer, sender: i64, branch: &str, source: &str, parents: &[&str]) {
    let services = server.server.services();
    let git = &services.git;
    let name = format!("refs/heads/{branch}");
    services
        .store
        .update(|tx| {
            let head = git.resolve_ref(tx, PUBLIC_REPO_ID, &name)?;
            let from = git.resolve_ref(tx, PUBLIC_REPO_ID, &format!("refs/heads/{source}"))?;
            let ObjectData::Commit(commit) = git.object(tx, PUBLIC_REPO_ID, from)?.data else {
                panic!("{source} is no commit");
            };
            let parents = parents
                .iter()
                .map(|parent| git.resolve_ref(tx, PUBLIC_REPO_ID, &format!("refs/heads/{parent}")))
                .collect::<Result<_, _>>()?;
            let new = git.write_commit(
                tx,
                PUBLIC_REPO_ID,
                &Commit {
                    tree: commit.tree,
                    parents,
                    author: Signature::seed(),
                    committer: Signature::seed(),
                    message: "same tree".into(),
                    gpg_signature: None,
                },
            )?;
            let forced = !git.is_ancestor(tx, PUBLIC_REPO_ID, head, new)?;
            Ok(git.update_ref(
                tx,
                PUBLIC_REPO_ID,
                sender,
                &name,
                Some(head),
                Some(new),
                forced,
            )?)
        })
        .unwrap_or_else(|e| panic!("move {branch} to the same tree: {e:?}"));
}

#[tokio::test]
async fn a_push_of_the_same_tree_onto_a_newer_base_that_takes_out_its_change_dismisses_approvals() {
    // Given a rule that dismisses stale approvals, and bob's approval of a pull request from topic
    let server = server_with_pull(&dismissing_rules_everywhere()).await;
    let alice = client(&server, ALICE_TOKEN);
    topic_pull(&server).await;
    approve(&server, 2).await;

    // When main gains later.txt, and alice force-pushes to topic a commit on main with the tree
    // of topic, so the diff now takes later.txt out
    commit(&server, ALICE_ID, "main", Some("later.txt"));
    commit_keeping_tree(&server, ALICE_ID, "topic", &["main"]);

    // Then the diff took a change that bob did not see, and the approval is dismissed
    assert_eq!(review_states(&alice, 2).await, [json!("DISMISSED")]);
}

#[tokio::test]
async fn a_base_push_onto_a_base_that_shares_no_history_dismisses_approvals() {
    // Given a rule that dismisses stale approvals, a pull request from topic, main force-pushed
    // to a commit with no parent, so the diff starts from the tip of main, and bob's approval
    let server = server_with_pull(&dismissing_rules_everywhere()).await;
    let alice = client(&server, ALICE_TOKEN);
    topic_pull(&server).await;
    let root = commit_changes(&server, ALICE_ID, "root", &[write("root.txt", "root\n")]);
    force_branch(&server, "main", root);
    approve(&server, 2).await;

    // When alice pushes a commit onto main that adds later.txt, which topic does not hold
    commit(&server, ALICE_ID, "main", Some("later.txt"));

    // Then the diff now removes later.txt, a change that bob did not see, and the approval is
    // dismissed
    assert_eq!(review_states(&alice, 2).await, [json!("DISMISSED")]);
}

#[tokio::test]
async fn a_base_that_takes_a_change_which_the_head_reverts_dismisses_approvals() {
    // Given a rule that dismisses stale approvals, and bob's approval of a pull request from
    // topic, whose later commits add gone.txt and remove it again
    let server = server_with_pull(&dismissing_rules_everywhere()).await;
    let alice = client(&server, ALICE_TOKEN);
    topic_pull(&server).await;
    let added = commit(&server, ALICE_ID, "topic", Some("gone.txt"));
    let removal = FileChange::Delete {
        path: "gone.txt".into(),
    };
    commit_changes(&server, ALICE_ID, "topic", &[removal]);
    approve(&server, 2).await;

    // When main moves to the commit that adds gone.txt, so the merge base moves forward with the
    // head tree kept, and the diff now removes gone.txt
    force_branch(&server, "main", added);

    // Then the removal is a change that bob did not see, and the approval is dismissed
    assert_eq!(review_states(&alice, 2).await, [json!("DISMISSED")]);
}

#[tokio::test]
async fn a_base_that_takes_a_mode_change_which_the_head_reverts_dismisses_approvals() {
    // Given a rule that dismisses stale approvals, and bob's approval of a pull request from
    // topic, whose later commits make main.txt executable and then edit it as a plain file
    let server = server_with_pull(&dismissing_rules_everywhere()).await;
    let alice = client(&server, ALICE_TOKEN);
    topic_pull(&server).await;
    let executable = FileChange::Write {
        path: "main.txt".into(),
        data: Arc::from(&b"change\n"[..]),
        mode: EntryMode::Executable,
    };
    let made_executable = commit_changes(&server, ALICE_ID, "topic", &[executable]);
    commit_changes(&server, ALICE_ID, "topic", &[write("main.txt", "edited\n")]);
    approve(&server, 2).await;

    // When main moves to the commit that makes main.txt executable, so the merge base moves
    // forward with the head tree kept, and the diff keeps the edit but now also drops the mode
    force_branch(&server, "main", made_executable);

    // Then the mode change is a change that bob did not see, and the approval is dismissed
    assert_eq!(review_states(&alice, 2).await, [json!("DISMISSED")]);
}

#[tokio::test]
async fn a_base_that_takes_the_first_of_two_edits_of_one_file_keeps_approvals() {
    // Given a rule that dismisses stale approvals, x.txt with five lines on main, and bob's
    // approval of a pull request from topic, whose later commits edit line 1 and then line 5
    let server = server_with_pull(&dismissing_rules_everywhere()).await;
    let alice = client(&server, ALICE_TOKEN);
    let lines = "a\nb\nc\nd\ne\n";
    commit_changes(&server, ALICE_ID, "main", &[write("x.txt", lines)]);
    topic_pull(&server).await;
    let first = commit_changes(
        &server,
        ALICE_ID,
        "topic",
        &[write("x.txt", &lines.replace('a', "A"))],
    );
    commit_changes(
        &server,
        ALICE_ID,
        "topic",
        &[write("x.txt", &lines.replace('a', "A").replace('e', "E"))],
    );
    approve(&server, 2).await;

    // When main moves to the commit that edits line 1, so the diff keeps only the edit of line 5
    force_branch(&server, "main", first);

    // Then the new diff is a part of the diff that bob saw, and the approval stays
    assert_eq!(review_states(&alice, 2).await, [json!("APPROVED")]);
}

#[tokio::test]
async fn a_base_that_takes_the_first_of_two_edits_of_touching_lines_keeps_approvals() {
    // Given a rule that dismisses stale approvals, x.txt with three lines on main, and bob's
    // approval of a pull request from topic, whose later commits edit line 1 and then line 2
    let server = server_with_pull(&dismissing_rules_everywhere()).await;
    let alice = client(&server, ALICE_TOKEN);
    commit_changes(&server, ALICE_ID, "main", &[write("x.txt", "a\nb\nc\n")]);
    topic_pull(&server).await;
    let first = commit_changes(&server, ALICE_ID, "topic", &[write("x.txt", "A\nb\nc\n")]);
    commit_changes(&server, ALICE_ID, "topic", &[write("x.txt", "A\nB\nc\n")]);
    approve(&server, 2).await;

    // When main moves to the commit that edits line 1, so the diff keeps only the edit of line 2
    force_branch(&server, "main", first);

    // Then the new diff is a part of the diff that bob saw, and the approval stays
    assert_eq!(review_states(&alice, 2).await, [json!("APPROVED")]);
}

#[tokio::test]
async fn a_reopen_after_a_merge_that_takes_out_new_base_changes_makes_its_pusher_the_last_pusher() {
    // Given a rule on every branch that needs one approval of the last push and keeps stale
    // approvals, and a pull request from topic, which bob approved and alice then closed
    let rules = ruleset("~ALL", &json!([]), &json!([reviews_rule(1, false, true)]));
    let server = server_with_pull(&[rules, computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    let bob = client(&server, BOB_TOKEN);
    topic_pull(&server).await;
    approve(&server, 2).await;
    set_topic_pull(&alice, &json!({"state": "closed"})).await;

    // When main gains later.txt, bob pushes to topic a merge of main with the tree of topic, so
    // the diff now takes later.txt out, and bob reopens the pull request
    commit(&server, ALICE_ID, "main", Some("later.txt"));
    commit_keeping_tree(&server, BOB_ID, "topic", &["topic", "main"]);
    set_topic_pull(&bob, &json!({"state": "open"})).await;

    // Then bob made the last push, so a new approval from bob does not count for it
    approve(&server, 2).await;
    assert_eq!(topic_decision(&alice).await, json!("REVIEW_REQUIRED"));
}

#[tokio::test]
async fn an_approval_of_a_closed_pull_request_after_a_base_force_push_is_dismissed_on_reopen() {
    // Given a pull request from topic that alice closed, and main then force-pushed back before
    // the commit that topic grew from
    let server = server_with_pull(&dismissing_rules_everywhere()).await;
    let alice = client(&server, ALICE_TOKEN);
    let older = topic_pull(&server).await;
    set_topic_pull(&alice, &json!({"state": "closed"})).await;
    force_branch(&server, "main", older);

    // When bob approves the closed pull request, whose files still show the diff on its old
    // base, and alice reopens it
    approve(&server, 2).await;
    set_topic_pull(&alice, &json!({"state": "open"})).await;

    // Then main.txt comes into the diff on the reopen and the approval is dismissed
    assert_eq!(review_states(&alice, 2).await, [json!("DISMISSED")]);
}

#[tokio::test]
async fn a_merge_base_change_that_adds_changes_needs_a_fresh_approval_of_the_last_push() {
    // Given a rule on every branch that needs one approval of the last push and keeps stale
    // approvals, a branch old at main's tip before main.txt, and bob's approval of topic
    let rules = ruleset("~ALL", &json!([]), &json!([reviews_rule(1, false, true)]));
    let server = server_with_pull(&[rules, computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    let older = topic_pull(&server).await;
    branch_at(&server, "old", older);
    approve(&server, 2).await;
    assert_eq!(topic_decision(&alice).await, json!("APPROVED"));

    // When alice moves the base to old, so main.txt comes into the diff
    set_topic_pull(&alice, &json!({"base": "old"})).await;

    // Then the approval stays but no longer counts, and a new one does
    assert_eq!(review_states(&alice, 2).await, [json!("APPROVED")]);
    assert_eq!(topic_decision(&alice).await, json!("REVIEW_REQUIRED"));
    approve(&server, 2).await;
    assert_eq!(topic_decision(&alice).await, json!("APPROVED"));

    // When alice moves the base back to main, so the diff only loses main.txt
    set_topic_pull(&alice, &json!({"base": "main"})).await;

    // Then no new change came in and the approval still counts
    assert_eq!(topic_decision(&alice).await, json!("APPROVED"));

    // When main is force-pushed back before the commit that topic grew from
    force_branch(&server, "main", older);

    // Then main.txt comes into the diff again and the approval no longer counts
    assert_eq!(topic_decision(&alice).await, json!("REVIEW_REQUIRED"));
}

#[tokio::test]
async fn an_approval_of_a_new_head_stays_when_its_test_merge_lands() {
    // Given a main that dismisses stale approvals and computes a test merge on the second
    // read, bob's approval of the pull request, and bob's pending review on the same head
    let server = server_with_pull(&[on_main(&json!([reviews_rule(1, true, false)]))]).await;
    let alice = client(&server, ALICE_TOKEN);
    let bob = client(&server, BOB_TOKEN);
    approve(&server, 1).await;
    let pending = bob.post(&format!("{PULL}/reviews"), &json!({})).await;
    assert_eq!(pending.status, StatusCode::OK, "{}", pending.json());
    let pending = pending.json()["id"].clone();

    // When alice pushes a change, bob submits the pending review as an approval, and two reads
    // compute the test merge of the new head
    commit(&server, ALICE_ID, "feature", Some("more.txt"));
    let submitted = bob
        .post(
            &format!("{PULL}/reviews/{pending}/events"),
            &json!({"event": "APPROVE"}),
        )
        .await;
    assert_eq!(submitted.status, StatusCode::OK, "{}", submitted.json());
    for _ in 0..2 {
        alice.get(PULL).await;
    }

    // Then the test merge is computed and only the approval of the old head is dismissed
    assert_eq!(alice.get(PULL).await.json()["mergeable"], true);
    assert_eq!(
        review_states(&alice, 1).await,
        [json!("DISMISSED"), json!("APPROVED")]
    );
    assert_eq!(decision(&alice).await, (json!("clean"), json!("APPROVED")));
}

#[tokio::test]
async fn a_rule_added_later_dismisses_only_for_changes_after_it() {
    // Given bob's approval of the pull request, and alice's change to the head, both before
    // main dismisses stale approvals
    let server = server_with_pull(&[computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    approve(&server, 1).await;
    commit(&server, ALICE_ID, "feature", Some("more.txt"));
    let mut rule = on_main(&json!([reviews_rule(0, true, false)]));
    rule.as_object_mut().map(|fields| fields.remove("kind"));
    let created = server.admin(Method::POST, "ruleset", Some(&rule)).await;
    assert_eq!(created.status, StatusCode::CREATED);

    // When alice pushes a commit to main that leaves the merge base where it was
    commit(&server, ALICE_ID, "main", Some("main.txt"));

    // Then no change came in after the rule, and the approval stays
    assert_eq!(review_states(&alice, 1).await, [json!("APPROVED")]);
}

fn force_branch(server: &TestServer, name: &str, at: ObjectId) {
    let services = server.server.services();
    services
        .store
        .update(|tx| {
            let name = format!("refs/heads/{name}");
            let old = services.git.resolve_ref(tx, PUBLIC_REPO_ID, &name)?;
            Ok(services.git.update_ref(
                tx,
                PUBLIC_REPO_ID,
                ALICE_ID,
                &name,
                Some(old),
                Some(at),
                true,
            )?)
        })
        .unwrap_or_else(|e| panic!("force {name}: {e:?}"));
}

#[tokio::test]
async fn a_dismissal_through_the_api_records_its_message_and_no_commit() {
    // Given bob's approval of the pull request
    let server = server_with_pull(&[]).await;
    let alice = client(&server, ALICE_TOKEN);
    approve(&server, 1).await;
    let approved = alice.get(&format!("{PULL}/reviews")).await.json()[0].clone();
    // When alice dismisses it with a message
    let dismissed = alice
        .call_json(
            Method::PUT,
            &format!("{PULL}/reviews/{}/dismissals", approved["id"]),
            &json!({"message": "Replaced"}),
        )
        .await;
    assert_eq!(dismissed.status, StatusCode::OK, "{}", dismissed.json());
    // Then the issue events record it by alice, with the message and without a commit key,
    // as live GitHub did for pytorch/pytorch event 37307536359 on 2026-11-25
    let events = dismissals(&alice, 1).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["actor"]["login"], "alice");
    assert_eq!(
        events[0]["dismissed_review"],
        json!({"state": "approved", "review_id": approved["id"], "dismissal_message": "Replaced"})
    );
    assert_eq!(events[0]["commit_id"], Value::Null);
}

fn delete_branch_on_merge(server: &TestServer) {
    server
        .server
        .services()
        .store
        .update(|tx| {
            let mut repos = tx.table_mut::<Repos>();
            let mut repo = repos
                .get(PUBLIC_REPO_ID)
                .map(|r| Repo::clone(r))
                .ok_or_else(hubdouble_model::ApiError::not_found)?;
            repo.delete_branch_on_merge = true;
            repos
                .replace(repo)
                .map_err(|e| hubdouble_model::ApiError::internal(format!("{e:?}")))?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("set delete_branch_on_merge: {e:?}"));
}

#[tokio::test]
async fn an_automatic_base_change_keeps_approvals_when_no_change_comes_in() {
    // Given a main one commit past feature's fork point, and a stacked branch on main's tip
    // whose pull request into feature bob approved
    let server = server_with_pull(&dismissing_rules_everywhere()).await;
    let alice = client(&server, ALICE_TOKEN);
    commit(&server, ALICE_ID, "main", Some("main.txt"));
    branch_at(&server, "stacked", branch_tip(&alice, "main").await);
    commit(&server, ALICE_ID, "stacked", Some("stacked.txt"));
    let opened = alice
        .post(
            &format!("{REPO}/pulls"),
            &json!({"title": "stacked", "head": "stacked", "base": "feature"}),
        )
        .await;
    assert_eq!(opened.status, StatusCode::CREATED, "{}", opened.json());
    approve(&server, 2).await;
    delete_branch_on_merge(&server);
    // When alice merges pull request 1 and its head branch goes
    let merged = merge_pull(&alice).await;
    assert_eq!(merged.status, StatusCode::OK, "{}", merged.json());
    // Then pull request 2 targets main and GitHub computes its mergeability
    let stacked = alice.get(&format!("{REPO}/pulls/2")).await.json();
    assert_eq!(stacked["base"]["ref"], "main");
    assert_eq!(stacked["mergeable"], true);
    // Then the merge base only moved forward, so the approval stays
    assert_eq!(review_states(&alice, 2).await, [json!("APPROVED")]);
    assert_eq!(dismissals(&alice, 2).await, Vec::<Value>::new());
}

const ZERO: &str = "0000000000000000000000000000000000000000";

async fn update_refs(client: &GoGithub, name: &str, before: &str, after: &str) -> Value {
    let repo = client.get(REPO).await.json();
    Graphql::new(client.clone())
        .query(
            "mutation($input: UpdateRefsInput!) {updateRefs(input: $input) {clientMutationId}}",
            &json!({"input": {"repositoryId": repo["node_id"], "refUpdates": [
                {"name": name, "beforeOid": before, "afterOid": after, "force": true}]}}),
        )
        .await
        .json()
}

#[tokio::test]
async fn the_default_branch_cannot_be_deleted_on_any_path() {
    // Given main, the default branch, with no ruleset, and a deletion ruleset on develop
    let rules = ruleset(
        "refs/heads/develop",
        &json!([]),
        &json!([{"type": "deletion"}]),
    );
    let server = server(&[rules]).await;
    let alice = client(&server, ALICE_TOKEN);
    let main = tip(&alice, "main").await;
    deliveries(&server).await;
    // When the repository admin deletes main through REST
    let answer = alice
        .call_json(
            Method::DELETE,
            &format!("{REPO}/git/refs/heads/main"),
            &json!({}),
        )
        .await;
    // Then GitHub refuses with 422 and the operation's docs
    let docs = "https://docs.github.com/rest/git/refs#delete-a-reference";
    assert_eq!(
        answer.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        answer.json()
    );
    assert_eq!(answer.json()["documentation_url"], docs);
    // When it deletes main through GraphQL updateRefs
    let answer = update_refs(&alice, "refs/heads/main", &main, ZERO).await;
    // Then the mutation fails as unprocessable
    assert_eq!(answer["errors"][0]["type"], "UNPROCESSABLE", "{answer}");
    // Then main stays and no ref event goes out
    assert_eq!(tip(&alice, "main").await, main);
    assert_no_ref_events(&server, "default branch").await;
    // When it deletes feature, which is not the default branch
    let answer = alice
        .call_json(
            Method::DELETE,
            &format!("{REPO}/git/refs/heads/feature"),
            &json!({}),
        )
        .await;
    // Then the branch goes and GitHub sends the push of the deletion
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let events: Vec<_> = deliveries(&server)
        .await
        .iter()
        .map(|d| d.header("x-github-event").to_owned())
        .collect();
    assert!(events.iter().any(|e| e == "push"), "{events:?}");
}

fn strict_checks(contexts: &[&str]) -> Value {
    let mut rule = required_checks(contexts, true);
    rule["parameters"]["strict_required_status_checks_policy"] = json!(true);
    rule
}

async fn merge_state_status(client: &GoGithub) -> Value {
    let pull = client.get(PULL).await.json();
    Graphql::new(client.clone())
        .query(
            "query($id: ID!) {node(id: $id) {... on PullRequest {mergeStateStatus}}}",
            &json!({"id": pull["node_id"]}),
        )
        .await
        .json()["data"]["node"]["mergeStateStatus"]
        .clone()
}

#[tokio::test]
async fn a_strict_check_refuses_the_merge_of_a_pull_request_behind_its_base() {
    // Given a main with a strict ci check, and pull request 1 whose head passes ci
    let rules = on_main(&json!([strict_checks(&["ci"])]));
    let server = server_with_pull(&[rules, computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    status(&alice, &tip(&alice, "feature").await, "ci", "success").await;
    // When main moves on, so the head lacks the base tip
    commit(&server, ALICE_ID, "main", Some("main.txt"));
    let main = tip(&alice, "main").await;
    // Then the pull request reads as behind and its merge is refused with 405
    assert_eq!(alice.get(PULL).await.json()["mergeable_state"], "behind");
    assert_eq!(merge_state_status(&alice).await, "BEHIND");
    assert_refused(
        &merge_pull(&alice).await,
        405,
        Some(PULL_MERGE_DOCS),
        "behind",
    );
    assert_eq!(tip(&alice, "main").await, main);
}

#[tokio::test]
async fn a_required_check_reads_the_latest_head_and_not_an_older_test_merge() {
    // Given a main that requires ci, a test merge that stays pending for many reads, and pull
    // request 1 whose settled test merge passes ci
    let rules = on_main(&json!([required_checks(&["ci"], false)]));
    let slow = json!({"kind": "mergeability", "repository": "acme/public", "reads": 1000});
    let server = server_with_pull(&[rules, slow]).await;
    let alice = client(&server, ALICE_TOKEN);
    let settle = || server.admin(Method::POST, "repos/acme/public/pulls/1/mergeability", None);
    assert_eq!(settle().await.status, StatusCode::OK);
    let old_merge = alice.get(PULL).await.json()["merge_commit_sha"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert_ne!(old_merge, "");
    status(&alice, &old_merge, "ci", "success").await;
    // When a push moves the head, its test merge is still pending, and ci fails on the new
    // head
    commit(&server, ALICE_ID, "feature", Some("src/next.txt"));
    assert_eq!(alice.get(PULL).await.json()["merge_commit_sha"], old_merge);
    let head = tip(&alice, "feature").await;
    status(&alice, &head, "ci", "failure").await;
    let main = tip(&alice, "main").await;
    // Then the merge is refused with 405, and main stays
    assert_refused(&merge_pull(&alice).await, 405, Some(PULL_MERGE_DOCS), "ci");
    assert_eq!(tip(&alice, "main").await, main);
}

#[tokio::test]
async fn a_check_on_the_test_merge_still_counts_after_an_unrelated_base_push() {
    // Given a main that requires ci without the strict rule, and pull request 1 whose test
    // merge passes ci
    let rules = on_main(&json!([required_checks(&["ci"], false)]));
    let server = server_with_pull(&[rules, computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    let test_merge = alice.get(PULL).await.json()["merge_commit_sha"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert_ne!(test_merge, "");
    status(&alice, &test_merge, "ci", "success").await;
    // When main moves on with a file the pull request does not touch
    commit(&server, ALICE_ID, "main", Some("main.txt"));
    assert_eq!(alice.get(PULL).await.json()["merge_commit_sha"], test_merge);
    // Then the pull request reads as clean and the merge goes through
    assert_eq!(alice.get(PULL).await.json()["mergeable_state"], "clean");
    let merged = merge_pull(&alice).await;
    assert_eq!(merged.status, StatusCode::OK, "{}", merged.json());
}

#[tokio::test]
async fn a_check_on_the_test_merge_of_an_older_head_counts_for_neither_read_nor_merge() {
    // Given a main that requires ci without the strict rule, a test merge that stays pending
    // for many reads, and pull request 1 whose settled test merge passes ci
    let rules = on_main(&json!([required_checks(&["ci"], false)]));
    let slow = json!({"kind": "mergeability", "repository": "acme/public", "reads": 1000});
    let server = server_with_pull(&[rules, slow]).await;
    let alice = client(&server, ALICE_TOKEN);
    let settle = || server.admin(Method::POST, "repos/acme/public/pulls/1/mergeability", None);
    assert_eq!(settle().await.status, StatusCode::OK);
    let test_merge = alice.get(PULL).await.json()["merge_commit_sha"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert_ne!(test_merge, "");
    status(&alice, &test_merge, "ci", "success").await;
    // When a push moves the head and ci has no result on the new head
    commit(&server, ALICE_ID, "feature", Some("src/next.txt"));
    let read = alice.get(PULL).await.json();
    assert_eq!(read["merge_commit_sha"], test_merge);
    let main = tip(&alice, "main").await;
    // Then the pull request does not read as clean and the merge is refused with 405
    assert_eq!(read["mergeable_state"], "unknown");
    assert_refused(&merge_pull(&alice).await, 405, Some(PULL_MERGE_DOCS), "ci");
    assert_eq!(tip(&alice, "main").await, main);
}

#[tokio::test]
async fn every_branch_and_tag_write_moves_pushed_at_and_leaves_updated_at() {
    // Given acme/public with pull request 1 from feature to main
    let server = server_with_pull(&[computed_at_once()]).await;
    let alice = client(&server, ALICE_TOKEN);
    let updated = alice.get(REPO).await.json()["updated_at"].clone();
    let main = tip(&alice, "main").await;
    let feature = tip(&alice, "feature").await;
    let writes: Vec<(&str, Method, String, Value)> = vec![
        (
            "branch create",
            Method::POST,
            "git/refs".into(),
            json!({"ref": "refs/heads/topic", "sha": main}),
        ),
        (
            "branch update",
            Method::PATCH,
            "git/refs/heads/topic".into(),
            json!({"sha": feature, "force": true}),
        ),
        (
            "tag create",
            Method::POST,
            "git/refs".into(),
            json!({"ref": "refs/tags/v9", "sha": main}),
        ),
        (
            "branch delete",
            Method::DELETE,
            "git/refs/heads/topic".into(),
            json!({}),
        ),
        (
            "pull merge",
            Method::PUT,
            "pulls/1/merge".into(),
            json!({"merge_method": "squash"}),
        ),
        (
            "branch merge",
            Method::POST,
            "merges".into(),
            json!({"base": "main", "head": "feature"}),
        ),
    ];
    for (step, method, path, body) in writes {
        // When the clock moves on and alice writes a branch or a tag
        server.clock.advance(60);
        let answer = alice
            .call_json(method, &format!("{REPO}/{path}"), &body)
            .await;
        assert!(answer.status.is_success(), "{step}: {}", answer.json());
        // Then pushed_at is the time of the write and updated_at stays
        let repo = alice.get(REPO).await.json();
        assert_eq!(repo["pushed_at"], server.clock.now().to_string(), "{step}");
        assert_eq!(repo["updated_at"], updated, "{step}");
    }
    // When createCommitOnBranch writes main
    server.clock.advance(60);
    let answer = Graphql::new(alice.clone())
        .query(
            "mutation($input: CreateCommitOnBranchInput!) {createCommitOnBranch(input: $input) {commit {oid}}}",
            &json!({"input": {"branch": {"repositoryNameWithOwner": "acme/public", "branchName": "main"},
                "expectedHeadOid": tip(&alice, "main").await, "message": {"headline": "direct"},
                "fileChanges": {"additions": [{"path": "x.txt", "contents": "eAo="}]}}}),
        )
        .await
        .json();
    assert_eq!(answer["errors"], Value::Null, "{answer}");
    // Then GraphQL pushedAt and REST pushed_at are its time, and updated_at stays
    let repo = alice.get(REPO).await.json();
    let now = server.clock.now().to_string();
    assert_eq!(repo["pushed_at"], now);
    assert_eq!(repo["updated_at"], updated);
    let read = Graphql::new(alice.clone())
        .query(
            "{repository(owner: \"acme\", name: \"public\") {pushedAt}}",
            &json!({}),
        )
        .await
        .json();
    assert_eq!(read["data"]["repository"]["pushedAt"], now, "{read}");
}

const PUSH_REPOSITORY_KEYS: [&str; 81] = [
    "archive_url",
    "archived",
    "assignees_url",
    "blobs_url",
    "branches_url",
    "clone_url",
    "collaborators_url",
    "comments_url",
    "commits_url",
    "compare_url",
    "contents_url",
    "contributors_url",
    "created_at",
    "custom_properties",
    "default_branch",
    "deployments_url",
    "description",
    "disabled",
    "downloads_url",
    "events_url",
    "fork",
    "forks",
    "forks_count",
    "forks_url",
    "full_name",
    "git_commits_url",
    "git_refs_url",
    "git_tags_url",
    "git_url",
    "has_downloads",
    "has_issues",
    "has_pages",
    "has_projects",
    "has_wiki",
    "homepage",
    "hooks_url",
    "html_url",
    "id",
    "is_template",
    "issue_comment_url",
    "issue_events_url",
    "issues_url",
    "keys_url",
    "labels_url",
    "language",
    "languages_url",
    "license",
    "master_branch",
    "merges_url",
    "milestones_url",
    "mirror_url",
    "name",
    "node_id",
    "notifications_url",
    "open_issues",
    "open_issues_count",
    "organization",
    "owner",
    "private",
    "pulls_url",
    "pushed_at",
    "releases_url",
    "size",
    "ssh_url",
    "stargazers",
    "stargazers_count",
    "stargazers_url",
    "statuses_url",
    "subscribers_url",
    "subscription_url",
    "svn_url",
    "tags_url",
    "teams_url",
    "topics",
    "trees_url",
    "updated_at",
    "url",
    "visibility",
    "watchers",
    "watchers_count",
    "web_commit_signoff_required",
];

#[tokio::test]
async fn a_push_delivery_has_the_push_form_of_the_repository() {
    // Given acme/public, owned by the acme organization
    let server = server(&[]).await;
    let alice = client(&server, ALICE_TOKEN);
    let read = alice.get(REPO).await.json();
    deliveries(&server).await;
    // When alice creates a branch at main
    server.clock.advance(60);
    let main = tip(&alice, "main").await;
    let answer = alice
        .post(
            &format!("{REPO}/git/refs"),
            &json!({"ref": "refs/heads/topic", "sha": main}),
        )
        .await;
    assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.json());
    // Then the push repository has the keys of octokit's push example, Unix times,
    // stargazers, master_branch, the owner's name and the web url as url, and the create
    // repository keeps the common form
    let sent = deliveries(&server).await;
    let payload = |event: &str| {
        sent.iter()
            .find(|d| d.header("x-github-event") == event)
            .unwrap_or_else(|| panic!("no {event} delivery"))
            .json()["repository"]
            .clone()
    };
    let push = payload("push");
    let mut keys: Vec<&str> = push
        .as_object()
        .map_or_default(|o| o.keys().map(String::as_str).collect());
    keys.sort_unstable();
    assert_eq!(keys, PUSH_REPOSITORY_KEYS);
    assert_eq!(push["url"], push["html_url"]);
    assert_eq!(push["url"], read["html_url"]);
    let created = Timestamp::parse(read["created_at"].as_str().unwrap_or_default())
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(push["created_at"], json!(created.0));
    assert_eq!(push["pushed_at"], json!(server.clock.now().0));
    assert_eq!(push["updated_at"], read["updated_at"]);
    assert_eq!(push["stargazers"], json!(0));
    assert_eq!(push["stargazers"], push["stargazers_count"]);
    assert_eq!(push["master_branch"], "main");
    assert_eq!(push["organization"], "acme");
    assert_eq!(push["owner"]["name"], "acme");
    let create = payload("create");
    assert_eq!(create["created_at"], read["created_at"]);
    assert_eq!(create.get("master_branch"), None);
}

#[tokio::test]
async fn a_pull_request_merge_of_each_method_sends_push_before_closed() {
    for method in ["merge", "squash", "rebase"] {
        // Given pull request 1 from feature to main, and an App that hears push and
        // pull_request
        let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
        for mut entry in fixture::seed() {
            if entry["kind"] == "app" {
                entry["events"] = json!(["push", "pull_request"]);
            }
            builder = builder.entry(entry);
        }
        let server = builder
            .entry(computed_at_once())
            .entry(pull_request())
            .start()
            .await;
        let alice = client(&server, ALICE_TOKEN);
        deliveries(&server).await;
        // When alice merges it with this method a minute later
        server.clock.advance(60);
        let merged = alice
            .call_json(
                Method::PUT,
                &format!("{PULL}/merge"),
                &json!({"merge_method": method}),
            )
            .await;
        assert_eq!(merged.status, StatusCode::OK, "{method}: {}", merged.json());
        // Then push is queued before pull_request closed, and closed carries the new pushed_at
        let sent = server.deliveries_in_queue_order().await;
        let order: Vec<(String, Value)> = sent
            .iter()
            .map(|d| {
                (
                    d.header("x-github-event").to_owned(),
                    d.json()["action"].clone(),
                )
            })
            .filter(|(event, action)| event == "push" || action == "closed")
            .collect();
        assert_eq!(
            order,
            [
                ("push".to_owned(), Value::Null),
                ("pull_request".to_owned(), json!("closed"))
            ],
            "{method}"
        );
        let closed = sent
            .iter()
            .find(|d| d.json()["action"] == "closed")
            .map_or_default(Delivery::json);
        let now = server.clock.now().to_string();
        assert_eq!(closed["repository"]["pushed_at"], now, "{method}");
        assert_eq!(alice.get(REPO).await.json()["pushed_at"], now, "{method}");
    }
}

#[tokio::test]
async fn a_pull_request_merge_of_each_method_is_a_pr_merge_activity() {
    for method in ["merge", "squash", "rebase"] {
        // Given pull request 1 from feature to main
        let server = server_with_pull(&[computed_at_once()]).await;
        let alice = client(&server, ALICE_TOKEN);
        // When alice merges it with this method
        let merged = alice
            .call_json(
                Method::PUT,
                &format!("{PULL}/merge"),
                &json!({"merge_method": method}),
            )
            .await;
        assert_eq!(merged.status, StatusCode::OK, "{method}: {}", merged.json());
        // Then the activity of main names the move to the merge as pr_merge
        let activity = alice
            .get(&format!("{REPO}/activity?ref=main&per_page=1"))
            .await
            .json();
        assert_eq!(activity[0]["activity_type"], "pr_merge", "{method}");
        assert_eq!(activity[0]["after"], merged.json()["sha"], "{method}");
    }
}

fn owners_rule() -> Value {
    let mut rule = reviews_rule(0, false, false);
    rule["parameters"]["require_code_owner_review"] = json!(true);
    rule
}

async fn approve_as(server: &TestServer, token: &str) {
    let answer = client(server, token)
        .post(
            &format!("{PULL}/reviews"),
            &json!({"event": "APPROVE", "body": "ok"}),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
}

#[tokio::test]
async fn a_code_owner_review_rule_waits_for_an_owner_of_every_changed_file() {
    // Given a CODEOWNERS file that gives src/ to bob, a main that needs code owner reviews,
    // and pull request 1 that changes src/feature.txt
    let rules = on_main(&json!([owners_rule()]));
    let server = server_where(&[rules, computed_at_once(), pull_request()], |repo| {
        repo["files"][".github/CODEOWNERS"] = json!("* @alice\n/src/ @bob\n");
        repo["collaborators"] = json!([{"login": "bob", "permission": "write"},
                                       {"login": "carol", "permission": "write"}]);
    })
    .await;
    let alice = client(&server, ALICE_TOKEN);
    let main = tip(&alice, "main").await;
    // Then the pull request waits for a review
    assert_eq!(
        decision(&alice).await,
        (json!("blocked"), json!("REVIEW_REQUIRED"))
    );
    assert_eq!(merge_state_status(&alice).await, "BLOCKED");
    // When carol, who writes but owns nothing, approves
    approve_as(&server, fixture::CAROL_TOKEN).await;
    // Then it still waits, and its merge is refused with 405
    assert_eq!(
        decision(&alice).await,
        (json!("blocked"), json!("REVIEW_REQUIRED"))
    );
    assert_refused(
        &merge_pull(&alice).await,
        405,
        Some(PULL_MERGE_DOCS),
        "carol",
    );
    assert_eq!(tip(&alice, "main").await, main);
    // When bob, the owner of src/, approves
    approve_as(&server, BOB_TOKEN).await;
    // Then the pull request is approved and merges
    assert_eq!(decision(&alice).await, (json!("clean"), json!("APPROVED")));
    assert_eq!(merge_state_status(&alice).await, "CLEAN");
    let merged = merge_pull(&alice).await;
    assert_eq!(merged.status, StatusCode::OK, "{}", merged.json());
}

fn owner_team(name: &str, privacy: &str, member: &str) -> Value {
    json!({"kind": "team", "org": "acme", "name": name, "privacy": privacy,
           "members": [{"login": member}],
           "repositories": [{"repository": "acme/public", "permission": "write"}]})
}

#[tokio::test]
async fn a_code_owner_line_that_the_errors_endpoint_reports_owns_nothing() {
    for (case, file) in [
        ("secret team", "* @carol\n/src/ @acme/hidden\n"),
        ("unknown user", "* @carol\n/src/ @bob @nobody\n"),
    ] {
        // Given a CODEOWNERS file whose src/ line names bob through a secret team with write
        // access or next to an unknown user, carol for every other file, and pull request 1
        // that changes src/feature.txt
        let extra = [
            on_main(&json!([owners_rule()])),
            computed_at_once(),
            pull_request(),
            owner_team("Hidden", "secret", "bob"),
        ];
        let server = server_where(&extra, |repo| {
            repo["files"][".github/CODEOWNERS"] = json!(file);
            repo["collaborators"] = json!([{"login": "bob", "permission": "write"},
                                           {"login": "carol", "permission": "write"}]);
        })
        .await;
        let alice = client(&server, ALICE_TOKEN);
        let main = tip(&alice, "main").await;
        let reported = alice.get(&format!("{REPO}/codeowners/errors")).await.json();
        // When bob approves
        approve_as(&server, BOB_TOKEN).await;
        // Then the errors endpoint reports the src/ line, which GitHub skips, so the file
        // falls to the * line and the merge waits for carol
        let lines: Vec<&Value> = reported["errors"]
            .as_array()
            .map_or_default(|e| e.iter().map(|e| &e["line"]).collect());
        assert_eq!(lines, [&json!(2)], "{case}: {reported}");
        assert_refused(&merge_pull(&alice).await, 405, Some(PULL_MERGE_DOCS), case);
        assert_eq!(tip(&alice, "main").await, main, "{case}");
        approve_as(&server, fixture::CAROL_TOKEN).await;
        let merged = merge_pull(&alice).await;
        assert_eq!(merged.status, StatusCode::OK, "{case}: {}", merged.json());
    }
}

#[tokio::test]
async fn a_skipped_code_owner_line_falls_to_the_last_valid_line_of_any_pattern() {
    for (case, file, other, owner) in [
        (
            "a later pattern",
            "/src/ @carol\n* @bob\n/src/ @nobody\n",
            fixture::CAROL_TOKEN,
            BOB_TOKEN,
        ),
        (
            "an earlier line of the same pattern",
            "* @bob\n/src/ @bob\n/src/ @carol\n/src/ @nobody\n",
            BOB_TOKEN,
            fixture::CAROL_TOKEN,
        ),
    ] {
        // Given a CODEOWNERS file whose last src/ line names an unknown user after a valid
        // line of the same pattern, and pull request 1 that changes src/feature.txt
        let extra = [
            on_main(&json!([owners_rule()])),
            computed_at_once(),
            pull_request(),
        ];
        let server = server_where(&extra, |repo| {
            repo["files"][".github/CODEOWNERS"] = json!(file);
            repo["collaborators"] = json!([{"login": "bob", "permission": "write"},
                                           {"login": "carol", "permission": "write"}]);
        })
        .await;
        let alice = client(&server, ALICE_TOKEN);
        let main = tip(&alice, "main").await;
        // When the writer who owns no valid last line approves
        approve_as(&server, other).await;
        // Then the merge waits for the owner of the last valid line that covers the file
        assert_refused(&merge_pull(&alice).await, 405, Some(PULL_MERGE_DOCS), case);
        assert_eq!(tip(&alice, "main").await, main, "{case}");
        approve_as(&server, owner).await;
        let merged = merge_pull(&alice).await;
        assert_eq!(merged.status, StatusCode::OK, "{case}: {}", merged.json());
    }
}

#[tokio::test]
async fn a_ready_pull_request_requests_its_code_owners_and_a_draft_waits_until_it_is_ready() {
    for draft in [false, true] {
        // Given a CODEOWNERS file that gives src/ to alice, carol and a team of bob
        let server = server_where(&[owner_team("Owners", "closed", "bob")], |repo| {
            repo["files"][".github/CODEOWNERS"] =
                json!("* @bob\n/src/ @alice @carol @acme/owners\n");
            repo["collaborators"] = json!([{"login": "bob", "permission": "write"},
                                           {"login": "carol", "permission": "write"}]);
        })
        .await;
        let alice = client(&server, ALICE_TOKEN);
        deliveries(&server).await;
        // When alice opens a pull request of feature, which changes src/feature.txt, ready or
        // as a draft that she then marks ready
        let opened = alice
            .post(
                &format!("{REPO}/pulls"),
                &json!({"title": "feature", "head": "feature", "base": "main", "draft": draft}),
            )
            .await;
        assert_eq!(opened.status, StatusCode::CREATED, "{}", opened.json());
        let mut pull = opened.json();
        if draft {
            assert_eq!(pull["requested_reviewers"], json!([]));
            assert_eq!(pull["requested_teams"], json!([]));
            let ready = Graphql::new(alice.clone())
                .query(
                    "mutation($id: ID!) { markPullRequestReadyForReview(input: {pullRequestId: $id}) \
                     { pullRequest { isDraft } } }",
                    &json!({"id": pull["node_id"]}),
                )
                .await
                .json();
            assert_eq!(
                ready["data"]["markPullRequestReadyForReview"]["pullRequest"]["isDraft"], false,
                "{ready}"
            );
            pull = alice
                .get(&format!("{REPO}/pulls/{}", pull["number"]))
                .await
                .json();
        }
        // Then GitHub requests carol and the team, the owners of src/feature.txt other than
        // alice, with one review_requested event each
        let logins: Vec<&Value> = pull["requested_reviewers"]
            .as_array()
            .map_or_default(|r| r.iter().map(|r| &r["login"]).collect());
        let slugs: Vec<&Value> = pull["requested_teams"]
            .as_array()
            .map_or_default(|t| t.iter().map(|t| &t["slug"]).collect());
        assert_eq!(logins, [&json!("carol")], "{draft}");
        assert_eq!(slugs, [&json!("owners")], "{draft}");
        let requested: Vec<(Value, Value)> = server
            .deliveries_in_queue_order()
            .await
            .iter()
            .map(Delivery::json)
            .filter(|d| d["action"] == "review_requested")
            .map(|d| {
                (
                    d["requested_reviewer"]["login"].clone(),
                    d["requested_team"]["slug"].clone(),
                )
            })
            .collect();
        assert_eq!(
            requested,
            [
                (json!("carol"), Value::Null),
                (Value::Null, json!("owners"))
            ],
            "{draft}"
        );
    }
}

#[tokio::test]
async fn a_code_owner_team_that_loses_write_access_hands_its_files_to_the_rule_before() {
    // Given a CODEOWNERS file that gives src/ to a team of bob with write access and every
    // other file to carol, and pull request 1 that changes src/feature.txt, whose merge state
    // was read once
    let extra = [
        on_main(&json!([owners_rule()])),
        computed_at_once(),
        pull_request(),
        owner_team("Owners", "closed", "bob"),
    ];
    let server = server_where(&extra, |repo| {
        repo["files"][".github/CODEOWNERS"] = json!("* @carol\n/src/ @acme/owners\n");
        repo["collaborators"] = json!([{"login": "bob", "permission": "write"},
                                       {"login": "carol", "permission": "write"}]);
    })
    .await;
    let alice = client(&server, ALICE_TOKEN);
    assert_eq!(
        decision(&alice).await,
        (json!("blocked"), json!("REVIEW_REQUIRED"))
    );
    // When the team keeps only read access and bob approves
    let lowered = server
        .admin(
            Method::PUT,
            "team/acme/owners/repos/acme/public",
            Some(&json!({"permission": "read"})),
        )
        .await;
    assert_eq!(lowered.status, StatusCode::NO_CONTENT);
    approve_as(&server, BOB_TOKEN).await;
    // Then the src/ rule names an owner who cannot write, so the file falls to the * rule and
    // the merge waits for carol
    assert_refused(&merge_pull(&alice).await, 405, Some(PULL_MERGE_DOCS), "bob");
    approve_as(&server, fixture::CAROL_TOKEN).await;
    let merged = merge_pull(&alice).await;
    assert_eq!(merged.status, StatusCode::OK, "{}", merged.json());
}

#[tokio::test]
async fn a_closed_pull_request_reads_its_code_owners_as_they_can_write_now() {
    // Given a CODEOWNERS file that gives src/ to a team of bob with write access and every
    // other file to carol, and pull request 1 that changes src/feature.txt, which bob approves
    let extra = [
        on_main(&json!([owners_rule()])),
        computed_at_once(),
        pull_request(),
        owner_team("Owners", "closed", "bob"),
    ];
    let server = server_where(&extra, |repo| {
        repo["files"][".github/CODEOWNERS"] = json!("* @carol\n/src/ @acme/owners\n");
        repo["collaborators"] = json!([{"login": "bob", "permission": "write"},
                                       {"login": "carol", "permission": "write"}]);
    })
    .await;
    let alice = client(&server, ALICE_TOKEN);
    approve_as(&server, BOB_TOKEN).await;
    assert_eq!(decision(&alice).await.1, "APPROVED");
    // When alice closes it and the team keeps only read access
    let closed = alice
        .call_json(Method::PATCH, PULL, &json!({"state": "closed"}))
        .await;
    assert_eq!(closed.status, StatusCode::OK, "{}", closed.json());
    let lowered = server
        .admin(
            Method::PUT,
            "team/acme/owners/repos/acme/public",
            Some(&json!({"permission": "read"})),
        )
        .await;
    assert_eq!(lowered.status, StatusCode::NO_CONTENT);
    // Then the file falls to the * rule, so the closed pull request waits for carol
    assert_eq!(decision(&alice).await.1, "REVIEW_REQUIRED");
}

#[tokio::test]
async fn a_codeowners_file_loads_only_while_it_is_under_three_megabytes() {
    for (size, status) in [
        (3 * 1024 * 1024 - 1, StatusCode::METHOD_NOT_ALLOWED),
        (3 * 1024 * 1024, StatusCode::OK),
    ] {
        // Given a CODEOWNERS file of one byte under 3 MiB, or of exactly 3 MiB, that gives every
        // file to carol, and a main that needs code owner reviews
        let mut file = String::from("* @carol\n");
        while file.len() < size {
            file.push_str("# a comment line that pads the file to the size of the limit\n");
        }
        file.truncate(size);
        let rules = on_main(&json!([owners_rule()]));
        let server = server_where(&[rules, computed_at_once(), pull_request()], |repo| {
            repo["files"][".github/CODEOWNERS"] = json!(file);
            repo["collaborators"] = json!([{"login": "bob", "permission": "write"},
                                           {"login": "carol", "permission": "write"}]);
        })
        .await;
        let alice = client(&server, ALICE_TOKEN);
        // When alice merges pull request 1 with no review
        let merged = merge_pull(&alice).await;
        // Then the smaller file loads and needs carol's review, and the 3 MiB one does not load
        assert_eq!(merged.status, status, "{size}: {}", merged.json());
    }
}

#[tokio::test]
async fn a_base_push_reads_the_code_owners_again_when_it_moves_the_merge_base_or_the_file() {
    for (case, merges) in [
        ("main adds an unrelated file", false),
        ("main takes in src/feature.txt", true),
        ("main gives every file to carol", true),
    ] {
        // Given a main whose CODEOWNERS gives src/ to bob and every other file to carol and
        // that needs code owner reviews, and pull request 1 whose head adds docs/notes.md on
        // the commit of feature that changes src/feature.txt
        let rules = on_main(&json!([owners_rule()]));
        let server = server_where(&[rules, computed_at_once(), pull_request()], |repo| {
            repo["files"][".github/CODEOWNERS"] = json!("* @carol\n/src/ @bob\n");
            repo["collaborators"] = json!([{"login": "bob", "permission": "write"},
                                           {"login": "carol", "permission": "write"}]);
        })
        .await;
        let alice = client(&server, ALICE_TOKEN);
        let first = tip(&alice, "feature").await;
        let notes = file_commit(&alice, &first, "docs/notes.md", "notes\n").await;
        let moved = alice
            .call_json(
                Method::PATCH,
                &format!("{REPO}/git/refs/heads/feature"),
                &json!({"sha": notes}),
            )
            .await;
        assert_eq!(moved.status, StatusCode::OK, "{case}: {}", moved.json());
        assert_eq!(
            decision(&alice).await,
            (json!("blocked"), json!("REVIEW_REQUIRED")),
            "{case}"
        );

        // When main moves forward, and carol approves
        match case {
            "main adds an unrelated file" => {
                commit(&server, ALICE_ID, "main", Some("unrelated.txt"));
            }
            "main takes in src/feature.txt" => {
                force_branch(
                    &server,
                    "main",
                    first.parse().unwrap_or_else(|e| panic!("{e}")),
                );
            }
            _ => {
                commit_changes(
                    &server,
                    ALICE_ID,
                    "main",
                    &[write(".github/CODEOWNERS", "* @carol\n")],
                );
            }
        }
        approve_as(&server, fixture::CAROL_TOKEN).await;

        // Then the merge still waits for bob while src/feature.txt is in the diff and bob owns
        // it, and goes through once main holds src/feature.txt or gives it to carol
        let merged = merge_pull(&alice).await;
        if merges {
            assert_eq!(merged.status, StatusCode::OK, "{case}: {}", merged.json());
        } else {
            assert_refused(&merged, 405, Some(PULL_MERGE_DOCS), case);
        }
    }
}

#[tokio::test]
async fn a_merge_waits_for_the_code_owners_of_the_base_before_the_merge() {
    for method in ["merge", "squash", "rebase"] {
        // Given a main whose CODEOWNERS gives src/ to bob and needs code owner reviews, and
        // pull request 1 whose head also gives every file to carol
        let rules = on_main(&json!([owners_rule()]));
        let server = server_where(&[rules, computed_at_once(), pull_request()], |repo| {
            repo["files"][".github/CODEOWNERS"] = json!("* @alice\n/src/ @bob\n");
            repo["collaborators"] = json!([{"login": "bob", "permission": "write"},
                                           {"login": "carol", "permission": "write"}]);
        })
        .await;
        let alice = client(&server, ALICE_TOKEN);
        let head = tip(&alice, "feature").await;
        let moved = file_commit(&alice, &head, ".github/CODEOWNERS", "* @carol\n").await;
        let answer = alice
            .call_json(
                Method::PATCH,
                &format!("{REPO}/git/refs/heads/feature"),
                &json!({"sha": moved}),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        let main = tip(&alice, "main").await;
        // When carol, an owner only in the merge result, approves and alice merges
        approve_as(&server, fixture::CAROL_TOKEN).await;
        let merged = alice
            .call_json(
                Method::PUT,
                &format!("{PULL}/merge"),
                &json!({"merge_method": method}),
            )
            .await;
        // Then the merge waits for bob, the owner of src/ on main, and main stays
        assert_refused(&merged, 405, Some(PULL_MERGE_DOCS), method);
        assert_eq!(tip(&alice, "main").await, main, "{method}");
    }
}

fn tag_ruleset(rules: &Value) -> Value {
    json!({"kind": "ruleset", "repository": "acme/public", "name": "tags",
           "target": "tag", "enforcement": "active", "bypass_actors": [],
           "conditions": {"ref_name": {"include": ["refs/tags/v*"], "exclude": []}},
           "rules": rules})
}

async fn tag_tip(client: &GoGithub, tag: &str) -> Answer {
    client.get(&format!("{REPO}/git/ref/tags/{tag}")).await
}

#[tokio::test]
async fn tag_rulesets_refuse_each_broken_rule_on_ref_writes() {
    for (rules, method, path, body, tag) in [
        (
            json!([{"type": "creation"}]),
            Method::POST,
            "git/refs",
            json!({"ref": "refs/tags/v2.0.0", "sha": "main"}),
            "v2.0.0",
        ),
        (
            json!([{"type": "update"}]),
            Method::PATCH,
            "git/refs/tags/v1.0.0",
            json!({"sha": "feature", "force": true}),
            "v1.0.0",
        ),
        (
            json!([{"type": "deletion"}]),
            Method::DELETE,
            "git/refs/tags/v1.0.0",
            json!({}),
            "v1.0.0",
        ),
        (
            json!([{"type": "non_fast_forward"}]),
            Method::PATCH,
            "git/refs/tags/vf",
            json!({"sha": "main", "force": true}),
            "vf",
        ),
    ] {
        // Given a tag ruleset on v* with this rule, and a vf tag at feature's tip
        let server = server(&[tag_ruleset(&rules)]).await;
        let alice = client(&server, ALICE_TOKEN);
        let feature = tip(&alice, "feature").await;
        ref_at(
            &server,
            "refs/tags/vf",
            feature.parse().unwrap_or_else(|e| panic!("{e:?}")),
        );
        let mut body = body.clone();
        if let Some(branch) = body["sha"].as_str().map(str::to_owned) {
            body["sha"] = json!(tip(&alice, &branch).await);
        }
        let before = tag_tip(&alice, tag).await.json();
        deliveries(&server).await;
        // When the repository admin writes the tag
        let answer = alice
            .call_json(method.clone(), &format!("{REPO}/{path}"), &body)
            .await;
        // Then GitHub refuses with 422, the tag stays and no ref event goes out
        let step = format!("{method} {path} {rules}");
        assert_refused(&answer, 422, None, &step);
        assert_eq!(tag_tip(&alice, tag).await.json(), before, "{step}");
        assert_no_ref_events(&server, &step).await;
    }
}

#[tokio::test]
async fn refs_to_a_tree_pass_the_tag_and_push_rules_that_need_commits() {
    // Given tag rules on v* that read history, a push ruleset, and a tag of main's tree
    let push = json!({"kind": "ruleset", "repository": "acme/public", "name": "push",
                      "target": "push", "enforcement": "active", "bypass_actors": [],
                      "rules": [{"type": "file_path_restriction",
                                 "parameters": {"restricted_file_paths": ["secrets/**"]}}]});
    let tags = tag_ruleset(&json!([{"type": "non_fast_forward"},
                                   {"type": "required_linear_history"}]));
    let server = private_server(&[tags, push]).await;
    let alice = client(&server, ALICE_TOKEN);
    let main = tip(&alice, "main").await;
    let tree = alice
        .get(&format!("{REPO}/git/commits/{main}"))
        .await
        .json()["tree"]["sha"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    ref_at(
        &server,
        "refs/tags/snapshot",
        tree.parse().unwrap_or_else(|e| panic!("{e:?}")),
    );
    let fine = file_commit(&alice, &main, "ok.md", "ok\n").await;
    // When the repository admin creates a v* tag of the tree and moves develop
    let tagged = alice
        .post(
            &format!("{REPO}/git/refs"),
            &json!({"ref": "refs/tags/v-tree", "sha": tree}),
        )
        .await;
    let moved = alice
        .call_json(
            Method::PATCH,
            &format!("{REPO}/git/refs/heads/develop"),
            &json!({"sha": fine}),
        )
        .await;
    // Then both writes go through
    assert_eq!(tagged.status, StatusCode::CREATED, "{}", tagged.json());
    assert_eq!(tagged.json()["object"]["sha"], json!(tree));
    assert_eq!(moved.status, StatusCode::OK, "{}", moved.json());
    assert_eq!(tip(&alice, "develop").await, fine);
}

async fn file_commit(client: &GoGithub, parent: &str, path: &str, content: &str) -> String {
    let base = client
        .get(&format!("{REPO}/git/commits/{parent}"))
        .await
        .json();
    let tree = client
        .post(
            &format!("{REPO}/git/trees"),
            &json!({"base_tree": base["tree"]["sha"],
                    "tree": [{"path": path, "mode": "100644", "type": "blob", "content": content}]}),
        )
        .await
        .json();
    let commit = client
        .post(
            &format!("{REPO}/git/commits"),
            &json!({"message": "add a file", "tree": tree["sha"], "parents": [parent]}),
        )
        .await
        .json();
    commit["sha"].as_str().unwrap_or_default().to_owned()
}

#[tokio::test]
async fn push_rulesets_refuse_restricted_files_on_every_write() {
    let big = "a".repeat(1024 * 1024 + 1);
    for (rule, path, content) in [
        (
            json!({"type": "file_path_restriction",
                   "parameters": {"restricted_file_paths": ["src/**", "src/.key"]}}),
            "src/.key",
            "key\n",
        ),
        (
            json!({"type": "max_file_path_length", "parameters": {"max_file_path_length": 10}}),
            "docs/a-long-name.md",
            "long\n",
        ),
        (
            json!({"type": "file_extension_restriction",
                   "parameters": {"restricted_file_extensions": ["*.exe"]}}),
            "tool.exe",
            "binary\n",
        ),
        (
            json!({"type": "max_file_size", "parameters": {"max_file_size": 1}}),
            "data.bin",
            big.as_str(),
        ),
    ] {
        // Given a push ruleset with this rule, and a commit on main that writes such a file
        let push = json!({"kind": "ruleset", "repository": "acme/public", "name": "push",
                          "target": "push", "enforcement": "active", "bypass_actors": [],
                          "rules": [rule]});
        let server = private_server(&[push]).await;
        let alice = client(&server, ALICE_TOKEN);
        let main = tip(&alice, "main").await;
        let sha = file_commit(&alice, &main, path, content).await;
        let fine = file_commit(&alice, &main, "src/.ok", "ok\n").await;
        deliveries(&server).await;
        // When the repository admin moves develop to it through REST
        let answer = alice
            .call_json(
                Method::PATCH,
                &format!("{REPO}/git/refs/heads/develop"),
                &json!({"sha": sha}),
            )
            .await;
        // Then GitHub refuses with 422, develop stays and no push goes out
        let step = format!("{rule}");
        assert_refused(&answer, 422, None, &step);
        assert_eq!(tip(&alice, "develop").await, main, "{step}");
        assert_no_ref_events(&server, &step).await;
        // When it creates a tag at that commit
        let answer = alice
            .post(
                &format!("{REPO}/git/refs"),
                &json!({"ref": "refs/tags/blocked", "sha": sha}),
            )
            .await;
        // Then the tag is refused too
        assert_refused(&answer, 422, None, &step);
        // When it creates a ref outside branches and tags at that commit
        let answer = alice
            .post(
                &format!("{REPO}/git/refs"),
                &json!({"ref": "refs/notes/blocked", "sha": sha}),
            )
            .await;
        // Then the push rules refuse it as well
        assert_refused(&answer, 422, None, &step);
        // When it moves develop to a commit that writes an allowed file
        let answer = alice
            .call_json(
                Method::PATCH,
                &format!("{REPO}/git/refs/heads/develop"),
                &json!({"sha": fine}),
            )
            .await;
        // Then the write goes through
        assert_eq!(answer.status, StatusCode::OK, "{step}: {}", answer.json());
    }
}

#[tokio::test]
async fn a_push_ruleset_checks_an_update_against_its_old_tip_only() {
    // Given a push ruleset on secrets/**, and a branch held that already points at a commit
    // adding a secret
    let push = json!({"kind": "ruleset", "repository": "acme/public", "name": "push",
                      "target": "push", "enforcement": "active", "bypass_actors": [],
                      "rules": [{"type": "file_path_restriction",
                                 "parameters": {"restricted_file_paths": ["secrets/**"]}}]});
    let server = private_server(&[push]).await;
    let alice = client(&server, ALICE_TOKEN);
    let main = tip(&alice, "main").await;
    let secret = file_commit(&alice, &main, "secrets/key.txt", "key\n").await;
    ref_at(
        &server,
        "refs/heads/held",
        secret.parse().unwrap_or_else(|e| panic!("{e:?}")),
    );
    // When develop moves from main to that commit
    let moved = alice
        .call_json(
            Method::PATCH,
            &format!("{REPO}/git/refs/heads/develop"),
            &json!({"sha": secret}),
        )
        .await;
    // Then the update adds the commit past its old tip and is refused, as only a new ref
    // leaves out what other branches and tags reach
    assert_refused(&moved, 422, None, "update");
    assert_eq!(tip(&alice, "develop").await, main);
    // When a new branch is created at that commit
    let created = alice
        .post(
            &format!("{REPO}/git/refs"),
            &json!({"ref": "refs/heads/copy", "sha": secret}),
        )
        .await;
    // Then it adds no commit that held does not reach, and goes through
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.json());
}

#[tokio::test]
async fn update_refs_checks_push_rules_the_same_in_any_order_of_its_changes() {
    for copy_first in [true, false] {
        // Given a push ruleset on secrets/**, and only held reaching a commit that adds a secret
        let push = json!({"kind": "ruleset", "repository": "acme/public", "name": "push",
                          "target": "push", "enforcement": "active", "bypass_actors": [],
                          "rules": [{"type": "file_path_restriction",
                                     "parameters": {"restricted_file_paths": ["secrets/**"]}}]});
        let server = private_server(&[push]).await;
        let alice = client(&server, ALICE_TOKEN);
        let main = tip(&alice, "main").await;
        let secret = file_commit(&alice, &main, "secrets/key.txt", "key\n").await;
        ref_at(
            &server,
            "refs/heads/held",
            secret.parse().unwrap_or_else(|e| panic!("{e:?}")),
        );
        let create = json!({"name": "refs/heads/copy", "beforeOid": ZERO, "afterOid": secret});
        let delete = json!({"name": "refs/heads/held", "beforeOid": secret, "afterOid": ZERO});
        let changes = if copy_first {
            [create, delete]
        } else {
            [delete, create]
        };
        // When one updateRefs call creates copy at that commit and deletes held
        let repo = alice.get(REPO).await.json();
        let answer = Graphql::new(alice.clone())
            .query(
                "mutation($input: UpdateRefsInput!) {updateRefs(input: $input) {clientMutationId}}",
                &json!({"input": {"repositoryId": repo["node_id"], "refUpdates": changes}}),
            )
            .await
            .json();
        // Then held reached the commit before the call, so the call adds no commit and goes
        // through: copy is at the commit and held is gone
        let step = format!("copy first: {copy_first}");
        assert!(answer.get("errors").is_none(), "{step}: {answer}");
        assert_eq!(tip(&alice, "copy").await, secret, "{step}");
        let held = alice.get(&format!("{REPO}/git/ref/heads/held")).await;
        assert_eq!(held.status, StatusCode::NOT_FOUND, "{step}");
    }
}

#[tokio::test]
async fn update_refs_refuses_two_changes_of_one_ref() {
    for forward in [true, false] {
        // Given develop at main's tip and two commits that follow it, one after the other
        let server = server(&[]).await;
        let alice = client(&server, ALICE_TOKEN);
        let main = tip(&alice, "main").await;
        let first = file_commit(&alice, &main, "a.txt", "a\n").await;
        let second = file_commit(&alice, &first, "b.txt", "b\n").await;
        deliveries(&server).await;
        let to_first = json!({"name": "refs/heads/develop", "beforeOid": main, "afterOid": first});
        let to_second =
            json!({"name": "refs/heads/develop", "beforeOid": first, "afterOid": second});
        let changes = if forward {
            [to_first, to_second]
        } else {
            [to_second, to_first]
        };
        // When one updateRefs call moves develop twice, each change after the one before
        let repo = alice.get(REPO).await.json();
        let answer = Graphql::new(alice.clone())
            .query(
                "mutation($input: UpdateRefsInput!) {updateRefs(input: $input) {clientMutationId}}",
                &json!({"input": {"repositoryId": repo["node_id"], "refUpdates": changes}}),
            )
            .await
            .json();
        // Then git allows one update per ref, so the call is refused, develop stays and no
        // push goes out
        let step = format!("forward: {forward}");
        assert_eq!(
            answer["data"]["updateRefs"],
            Value::Null,
            "{step}: {answer}"
        );
        assert_eq!(
            answer["errors"][0]["type"], "UNPROCESSABLE",
            "{step}: {answer}"
        );
        assert_eq!(tip(&alice, "develop").await, main, "{step}");
        assert_no_ref_events(&server, &step).await;
    }
}

#[tokio::test]
async fn update_refs_counts_a_commit_that_only_its_own_new_refs_reach_as_added() {
    for second in ["refs/heads/other", "refs/tags/other"] {
        // Given a push ruleset on secrets/**, and a commit that adds a secret and that no ref
        // reaches
        let push = json!({"kind": "ruleset", "repository": "acme/public", "name": "push",
                          "target": "push", "enforcement": "active", "bypass_actors": [],
                          "rules": [{"type": "file_path_restriction",
                                     "parameters": {"restricted_file_paths": ["secrets/**"]}}]});
        let server = private_server(&[push]).await;
        let alice = client(&server, ALICE_TOKEN);
        let main = tip(&alice, "main").await;
        let secret = file_commit(&alice, &main, "secrets/key.txt", "key\n").await;
        deliveries(&server).await;
        // When one updateRefs call creates copy and a second new ref at that commit
        let repo = alice.get(REPO).await.json();
        let changes = [
            json!({"name": "refs/heads/copy", "beforeOid": ZERO, "afterOid": secret}),
            json!({"name": second, "beforeOid": ZERO, "afterOid": secret}),
        ];
        let answer = Graphql::new(alice.clone())
            .query(
                "mutation($input: UpdateRefsInput!) {updateRefs(input: $input) {clientMutationId}}",
                &json!({"input": {"repositoryId": repo["node_id"], "refUpdates": changes}}),
            )
            .await
            .json();
        // Then each new ref adds the commit, as neither held it before the call, so the call
        // is refused and writes neither ref
        assert_eq!(
            answer["data"]["updateRefs"],
            Value::Null,
            "{second}: {answer}"
        );
        assert_eq!(
            answer["errors"][0]["type"], "UNPROCESSABLE",
            "{second}: {answer}"
        );
        for name in ["refs/heads/copy", second] {
            let path = format!("{REPO}/git/ref/{}", &name["refs/".len()..]);
            let read = alice.get(&path).await;
            assert_eq!(read.status, StatusCode::NOT_FOUND, "{second}: {name}");
        }
        assert_no_ref_events(&server, second).await;
    }
}

#[tokio::test]
async fn a_file_size_push_rule_skips_a_submodule_entry() {
    // Given a max file size push ruleset, and a commit that adds a submodule at a commit this
    // repository does not hold
    let push = json!({"kind": "ruleset", "repository": "acme/public", "name": "push",
                      "target": "push", "enforcement": "active", "bypass_actors": [],
                      "rules": [{"type": "max_file_size", "parameters": {"max_file_size": 1}}]});
    let server = private_server(&[push]).await;
    let alice = client(&server, ALICE_TOKEN);
    let main = tip(&alice, "main").await;
    let base = alice
        .get(&format!("{REPO}/git/commits/{main}"))
        .await
        .json();
    let tree = alice
        .post(
            &format!("{REPO}/git/trees"),
            &json!({"base_tree": base["tree"]["sha"],
                    "tree": [{"path": "vendor/lib", "mode": "160000", "type": "commit",
                              "sha": "1111111111111111111111111111111111111111"}]}),
        )
        .await;
    assert_eq!(tree.status, StatusCode::CREATED, "{}", tree.json());
    let commit = alice
        .post(
            &format!("{REPO}/git/commits"),
            &json!({"message": "add a submodule", "tree": tree.json()["sha"],
                    "parents": [main]}),
        )
        .await
        .json();
    // When develop moves to it
    let moved = alice
        .call_json(
            Method::PATCH,
            &format!("{REPO}/git/refs/heads/develop"),
            &json!({"sha": commit["sha"]}),
        )
        .await;
    // Then the write goes through, as a submodule is no file the rule measures
    assert_eq!(moved.status, StatusCode::OK, "{}", moved.json());
}

#[tokio::test]
async fn a_push_ruleset_refuses_a_pull_request_merge_that_brings_in_a_restricted_file() {
    // Given a push ruleset on secrets/**, and a feature branch that adds a secret
    let push = json!({"kind": "ruleset", "repository": "acme/public", "name": "push",
                      "target": "push", "enforcement": "active", "bypass_actors": [],
                      "rules": [{"type": "file_path_restriction",
                                 "parameters": {"restricted_file_paths": ["secrets/**"]}}]});
    let server = private_server(&[push, computed_at_once(), pull_request()]).await;
    let alice = client(&server, ALICE_TOKEN);
    commit(&server, ALICE_ID, "feature", Some("secrets/key.txt"));
    let main = tip(&alice, "main").await;
    // When alice merges the pull request
    let answer = merge_pull(&alice).await;
    // Then GitHub refuses with 405 and main stays
    assert_refused(&answer, 405, Some(PULL_MERGE_DOCS), "merge");
    assert_eq!(tip(&alice, "main").await, main);
}

#[tokio::test]
async fn an_organization_push_ruleset_blocks_pushes_to_private_repositories_only() {
    for (private, want) in [
        (true, StatusCode::UNPROCESSABLE_ENTITY),
        (false, StatusCode::OK),
    ] {
        // Given an acme push ruleset on secrets/** for every repository, and a commit that adds
        // a secret
        let push = json!({"kind": "ruleset", "org": "acme", "name": "push", "target": "push",
                          "enforcement": "active", "bypass_actors": [],
                          "conditions": {"repository_name": {"include": ["~ALL"], "exclude": []}},
                          "rules": [{"type": "file_path_restriction",
                                     "parameters": {"restricted_file_paths": ["secrets/**"]}}]});
        let server = if private {
            private_server(&[push]).await
        } else {
            server(&[push]).await
        };
        let alice = client(&server, ALICE_TOKEN);
        let main = tip(&alice, "main").await;
        let secret = file_commit(&alice, &main, "secrets/key.txt", "key\n").await;

        // When develop moves to it
        let answer = alice
            .call_json(
                Method::PATCH,
                &format!("{REPO}/git/refs/heads/develop"),
                &json!({"sha": secret}),
            )
            .await;

        // Then a private repository refuses it and a public one takes it
        assert_eq!(answer.status, want, "private {private}: {}", answer.json());
    }
}

#[tokio::test]
async fn a_private_repository_made_public_disables_its_push_rulesets() {
    // Given a private repository with a push ruleset and a branch ruleset
    let push = json!({"kind": "ruleset", "id": 8301, "repository": "acme/public", "name": "push",
                      "target": "push", "enforcement": "active", "bypass_actors": [],
                      "rules": [{"type": "file_path_restriction",
                                 "parameters": {"restricted_file_paths": ["secrets/**"]}}]});
    let mut branch = on_main(&json!([{"type": "deletion"}]));
    branch["id"] = json!(8302);
    let server = private_server(&[push, branch]).await;

    // When it is made public
    let answer = server
        .admin(Method::PATCH, REPO, Some(&json!({"private": false})))
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);

    // Then its push ruleset reads disabled, and its branch ruleset stays active
    let alice = client(&server, ALICE_TOKEN);
    for (id, enforcement) in [(8301, "disabled"), (8302, "active")] {
        let ruleset = alice.get(&format!("{REPO}/rulesets/{id}")).await;
        assert_eq!(ruleset.status, StatusCode::OK, "{id}");
        assert_eq!(ruleset.json()["enforcement"], enforcement, "{id}");
    }
}

#[tokio::test]
async fn a_branch_that_only_rulesets_cover_reads_as_protected_without_classic_protection() {
    // Given a ruleset on main only
    let server = server(&[on_main(&json!([{"type": "deletion"}]))]).await;
    let alice = client(&server, ALICE_TOKEN);
    // When main and develop are read
    let main = alice.get(&format!("{REPO}/branches/main")).await.json();
    let develop = alice.get(&format!("{REPO}/branches/develop")).await.json();
    // Then main is protected with classic protection off, as live GitHub answers
    let off = json!({"enabled": false, "required_status_checks":
                     {"enforcement_level": "off", "contexts": [], "checks": []}});
    assert_eq!(main["protected"], true);
    assert_eq!(main["protection"], off);
    assert_eq!(develop["protected"], false);
    assert_eq!(develop["protection"], off);
    deliveries(&server).await;
    // When a status is set on main's tip, which develop shares
    status(&alice, &tip(&alice, "main").await, "ci", "success").await;
    // Then the status webhook marks main protected and develop not
    let hooks: Vec<Value> = deliveries(&server)
        .await
        .iter()
        .filter(|d| d.header("x-github-event") == "status")
        .map(Delivery::json)
        .collect();
    assert_eq!(hooks.len(), 1, "{hooks:?}");
    let protected = |name: &str| {
        hooks[0]["branches"]
            .as_array()
            .and_then(|all| all.iter().find(|b| b["name"] == name))
            .map(|b| b["protected"].clone())
    };
    assert_eq!(protected("main"), Some(json!(true)));
    assert_eq!(protected("develop"), Some(json!(false)));
}
