use std::collections::BTreeMap;
use std::sync::Arc;

use http::{Method, StatusCode};
use hubdouble_api_issues::{Dependencies, Relations, SubIssues};
use hubdouble_model::{Access, Clock, Repo, Token, TokenKind};
use hubdouble_store::{Repos, Tokens};
use hubdouble_testkit::fixture::{
    ALICE, ALICE_ID, ALICE_TOKEN, APP_ID, APP_PUBLIC_KEY, BOB_TOKEN, CAROL, CAROL_TOKEN,
    INSTALLATION_ID, ORG, PRIVATE_REPO_ID, PUBLIC_REPO_ID, WEBHOOK_SECRET, WEBHOOK_URL_ENV,
};
use hubdouble_testkit::validate::webhook_payload;
use hubdouble_testkit::{Answer, Delivery, GoGithub, TestServer};
use serde_json::{Value, json};

const EVENTS_APP_ID: i64 = 4011;
const EVENTS_INSTALLATION_ID: i64 = 5011;
const PERSONAL_APP_ID: i64 = 4012;
const TEAM_REPO_ID: i64 = 3013;
const TEAM: &str = "repos/acme/team";
const PERSONAL_INSTALLATION_ID: i64 = 5012;
const OWN_REPO_ID: i64 = 3011;
const REPO: &str = "repos/acme/public";
const PRIVATE: &str = "repos/acme/private";
const OWN: &str = "repos/alice/own";

async fn start() -> TestServer {
    let permissions = json!({"issues": "read", "metadata": "read"});
    TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "pull_request", "repository": "acme/public", "user": ALICE,
                      "title": "Ship the feature", "head": "feature", "base": "main"}),
        )
        .entry(
            json!({"kind": "repository", "id": OWN_REPO_ID, "owner": ALICE, "name": "own",
                      "visibility": "public", "has_issues": true,
                      "files": {"README.md": "# own\n"}}),
        )
        .entry(
            json!({"kind": "repository", "id": TEAM_REPO_ID, "owner": ORG, "name": "team",
                      "visibility": "public", "has_issues": true,
                      "files": {"README.md": "# team\n"},
                      "collaborators": [{"login": CAROL, "permission": "triage"}]}),
        )
        .entry(
            json!({"kind": "app", "id": EVENTS_APP_ID, "slug": "relationships-app", "owner": ORG,
                      "public_key": APP_PUBLIC_KEY,
                      "webhook": {"url": format!("{{{{env \"{WEBHOOK_URL_ENV}\"}}}}"),
                                  "secret": WEBHOOK_SECRET},
                      "permissions": permissions,
                      "events": ["sub_issues", "issue_dependencies", "issue_relates_to"]}),
        )
        .entry(json!({"kind": "installation", "id": EVENTS_INSTALLATION_ID,
                      "app": "relationships-app", "account": ORG,
                      "repository_selection": "all", "permissions": permissions}))
        .start()
        .await
}

fn client(server: &TestServer, token: &str) -> GoGithub {
    GoGithub::new(server).with_token(token)
}

struct Made {
    id: i64,
    number: i64,
}

async fn issue(gh: &GoGithub, repo: &str, title: &str) -> Made {
    let answer = gh
        .post(&format!("{repo}/issues"), &json!({"title": title}))
        .await;
    assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.json());
    let v = answer.json();
    Made {
        id: number_of(&v["id"]),
        number: number_of(&v["number"]),
    }
}

fn number_of(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("not a number: {v}"))
}

async fn read(gh: &GoGithub, path: &str) -> Value {
    let answer = gh.get(path).await;
    assert_eq!(answer.status, StatusCode::OK, "{path}: {}", answer.json());
    answer.json()
}

async fn add_sub(gh: &GoGithub, parent: &Made, sub: &Made) -> Answer {
    gh.post(
        &format!("{REPO}/issues/{}/sub_issues", parent.number),
        &json!({"sub_issue_id": sub.id}),
    )
    .await
}

fn ids(list: &Value) -> Vec<i64> {
    list.as_array()
        .unwrap_or_else(|| panic!("not a list: {list}"))
        .iter()
        .map(|i| number_of(&i["id"]))
        .collect()
}

fn sent(all: &[Delivery], event: &str, action: &str) -> Vec<(String, Value)> {
    all.iter()
        .filter(|d| {
            d.header("x-github-hook-installation-target-id") == EVENTS_APP_ID.to_string()
                && d.header("x-github-event") == event
        })
        .map(|d| (d, d.json()))
        .filter(|(_, p)| p["action"] == json!(action))
        .map(|(d, p)| {
            if let Err(errors) = webhook_payload(event, Some(action), &p) {
                panic!("{event}.{action} breaks the described schema: {errors:?}");
            }
            assert!(d.signed_with(WEBHOOK_SECRET));
            let repo = p["repository"]["full_name"]
                .as_str()
                .unwrap_or_else(|| panic!("no repository: {p}"))
                .to_owned();
            (repo, p)
        })
        .collect()
}

#[tokio::test]
async fn sub_issues_list_in_their_parents_order_and_each_names_its_parent() {
    // Given a parent with three sub-issues, the last one from another repository of the owner
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let parent = issue(&alice, REPO, "parent").await;
    let first = issue(&alice, REPO, "first").await;
    let second = issue(&alice, REPO, "second").await;
    let private = issue(&alice, PRIVATE, "private").await;

    // When alice adds them in that order and closes the second
    let added = add_sub(&alice, &parent, &first).await;
    assert_eq!(
        add_sub(&alice, &parent, &second).await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        add_sub(&alice, &parent, &private).await.status,
        StatusCode::CREATED
    );
    let closed = alice
        .call_json(
            Method::PATCH,
            &format!("{REPO}/issues/{}", second.number),
            &json!({"state": "closed", "state_reason": "not_planned"}),
        )
        .await;
    assert_eq!(closed.status, StatusCode::OK);

    // Then the answer is the parent, the list keeps their order, and each names the parent
    assert_eq!(added.status, StatusCode::CREATED);
    assert_eq!(added.json()["id"], json!(parent.id));
    assert_eq!(
        added.json()["sub_issues_summary"],
        json!({"total": 1, "completed": 0, "percent_completed": 0})
    );
    let path = format!("{REPO}/issues/{}/sub_issues", parent.number);
    let listed = read(&alice, &path).await;
    assert_eq!(ids(&listed), [first.id, second.id, private.id]);
    let parent_url = format!(
        "{}/{REPO}/issues/{}",
        alice.base().trim_end_matches('/'),
        parent.number
    );
    for item in listed.as_array().unwrap() {
        assert_eq!(item["parent_issue_url"], json!(parent_url));
    }
    let now = read(&alice, &format!("{REPO}/issues/{}", parent.number)).await;
    assert_eq!(
        now["sub_issues_summary"],
        json!({"total": 3, "completed": 1, "percent_completed": 33})
    );
    assert!(now.get("parent_issue_url").is_none());
    let got = read(
        &alice,
        &format!("{PRIVATE}/issues/{}/parent", private.number),
    )
    .await;
    assert_eq!(got["id"], json!(parent.id));
    let none = alice
        .get(&format!("{REPO}/issues/{}/parent", parent.number))
        .await;
    assert_eq!(none.status, StatusCode::NOT_FOUND);

    // And a reader who cannot see the private repository does not see its sub-issue
    let bob = client(&server, BOB_TOKEN);
    let seen = read(&bob, &path).await;
    assert_eq!(ids(&seen), [first.id, second.id]);
    let paged = read(&alice, &format!("{path}?per_page=2&page=2")).await;
    assert_eq!(ids(&paged), [private.id]);
}

#[tokio::test]
async fn a_sub_issue_moves_after_or_before_a_sibling_and_leaves_its_parent() {
    // Given a parent with three sub-issues
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let parent = issue(&alice, REPO, "parent").await;
    let mut subs = Vec::new();
    for title in ["a", "b", "c"] {
        let sub = issue(&alice, REPO, title).await;
        assert_eq!(
            add_sub(&alice, &parent, &sub).await.status,
            StatusCode::CREATED
        );
        subs.push(sub);
    }
    let priority = format!("{REPO}/issues/{}/sub_issues/priority", parent.number);
    let list = format!("{REPO}/issues/{}/sub_issues", parent.number);

    // When the first moves after the third, then the third before the second
    let after = alice
        .call_json(
            Method::PATCH,
            &priority,
            &json!({"sub_issue_id": subs[0].id, "after_id": subs[2].id}),
        )
        .await;
    let after_order = ids(&read(&alice, &list).await);
    let before = alice
        .call_json(
            Method::PATCH,
            &priority,
            &json!({"sub_issue_id": subs[2].id, "before_id": subs[1].id}),
        )
        .await;
    let before_order = ids(&read(&alice, &list).await);

    // Then each answers the parent and the list follows
    assert_eq!(after.status, StatusCode::OK);
    assert_eq!(after.json()["id"], json!(parent.id));
    assert_eq!(after_order, [subs[1].id, subs[2].id, subs[0].id]);
    assert_eq!(before.status, StatusCode::OK);
    assert_eq!(before_order, [subs[2].id, subs[1].id, subs[0].id]);

    // When the second is removed
    let removed = alice
        .call_json(
            Method::DELETE,
            &format!("{REPO}/issues/{}/sub_issue", parent.number),
            &json!({"sub_issue_id": subs[1].id}),
        )
        .await;

    // Then the answer is the parent with the summary from before the removal, and it is gone
    assert_eq!(removed.status, StatusCode::OK);
    assert_eq!(removed.json()["id"], json!(parent.id));
    assert_eq!(removed.json()["sub_issues_summary"]["total"], json!(3));
    assert_eq!(ids(&read(&alice, &list).await), [subs[2].id, subs[0].id]);
    let left = read(&alice, &format!("{REPO}/issues/{}", subs[1].number)).await;
    assert!(left.get("parent_issue_url").is_none());
    let gone = alice
        .get(&format!("{REPO}/issues/{}/parent", subs[1].number))
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_sub_issue_write_refuses_what_github_refuses() {
    // Given a parent with one sub-issue, another issue, a pull request and an issue of another owner
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let parent = issue(&alice, REPO, "parent").await;
    let sub = issue(&alice, REPO, "sub").await;
    let other = issue(&alice, REPO, "other").await;
    let foreign = issue(&alice, OWN, "foreign").await;
    assert_eq!(
        add_sub(&alice, &parent, &sub).await.status,
        StatusCode::CREATED
    );
    let pull = read(&alice, &format!("{REPO}/issues/1")).await;
    let pull = Made {
        id: pull["id"].as_i64().unwrap(),
        number: 1,
    };
    let bob = client(&server, BOB_TOKEN);
    let priority = format!("{REPO}/issues/{}/sub_issues/priority", parent.number);

    // When alice adds what GitHub refuses, and a reader adds a sub-issue
    let itself = add_sub(&alice, &parent, &parent).await;
    let twice = add_sub(&alice, &parent, &sub).await;
    let second_parent = add_sub(&alice, &other, &sub).await;
    let cycle = add_sub(&alice, &sub, &parent).await;
    let of_pull = add_sub(&alice, &parent, &pull).await;
    let other_owner = add_sub(&alice, &parent, &foreign).await;
    let missing = alice
        .post(
            &format!("{REPO}/issues/{}/sub_issues", parent.number),
            &json!({}),
        )
        .await;
    let unknown = alice
        .post(
            &format!("{REPO}/issues/{}/sub_issues", parent.number),
            &json!({"sub_issue_id": 999_999_999}),
        )
        .await;
    let by_reader = add_sub(&bob, &parent, &other).await;
    let both = alice
        .call_json(
            Method::PATCH,
            &priority,
            &json!({"sub_issue_id": sub.id, "after_id": sub.id, "before_id": sub.id}),
        )
        .await;
    let stranger = alice
        .call_json(
            Method::PATCH,
            &priority,
            &json!({"sub_issue_id": sub.id, "after_id": other.id}),
        )
        .await;
    let not_a_child = alice
        .call_json(
            Method::DELETE,
            &format!("{REPO}/issues/{}/sub_issue", parent.number),
            &json!({"sub_issue_id": other.id}),
        )
        .await;

    // Then each is refused and the parent keeps its one sub-issue
    for (answer, status) in [
        (&itself, StatusCode::UNPROCESSABLE_ENTITY),
        (&twice, StatusCode::UNPROCESSABLE_ENTITY),
        (&second_parent, StatusCode::UNPROCESSABLE_ENTITY),
        (&cycle, StatusCode::UNPROCESSABLE_ENTITY),
        (&of_pull, StatusCode::UNPROCESSABLE_ENTITY),
        (&other_owner, StatusCode::UNPROCESSABLE_ENTITY),
        (&missing, StatusCode::UNPROCESSABLE_ENTITY),
        (&unknown, StatusCode::NOT_FOUND),
        (&by_reader, StatusCode::FORBIDDEN),
        (&both, StatusCode::UNPROCESSABLE_ENTITY),
        (&stranger, StatusCode::UNPROCESSABLE_ENTITY),
        (&not_a_child, StatusCode::NOT_FOUND),
    ] {
        assert_eq!(answer.status, status, "{}", answer.json());
    }
    let listed = read(
        &alice,
        &format!("{REPO}/issues/{}/sub_issues", parent.number),
    )
    .await;
    assert_eq!(ids(&listed), [sub.id]);
    let of_other = read(
        &alice,
        &format!("{REPO}/issues/{}/sub_issues", other.number),
    )
    .await;
    assert_eq!(ids(&of_other), Vec::<i64>::new());
    let pull_list = read(&alice, &format!("{REPO}/issues/1/sub_issues")).await;
    assert_eq!(pull_list, json!([]));
}

#[tokio::test]
async fn a_parent_takes_at_most_100_sub_issues_and_a_tree_at_most_eight_levels() {
    // Given a parent with 100 sub-issues and a chain of eight nested issues
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let parent = issue(&alice, REPO, "parent").await;
    for n in 0..100 {
        let sub = issue(&alice, REPO, &format!("sub {n}")).await;
        assert_eq!(
            add_sub(&alice, &parent, &sub).await.status,
            StatusCode::CREATED
        );
    }
    let mut chain = vec![issue(&alice, REPO, "level 1").await];
    for level in 2..=8 {
        let next = issue(&alice, REPO, &format!("level {level}")).await;
        let added = add_sub(&alice, chain.last().unwrap(), &next).await;
        assert_eq!(added.status, StatusCode::CREATED, "level {level}");
        chain.push(next);
    }
    let extra = issue(&alice, REPO, "one too many").await;

    // When a 101st sub-issue and a ninth level are added
    let too_many = add_sub(&alice, &parent, &extra).await;
    let too_deep = add_sub(&alice, chain.last().unwrap(), &extra).await;
    let top = issue(&alice, REPO, "above the chain").await;
    let above = add_sub(&alice, &top, &chain[0]).await;

    // Then both are refused
    assert_eq!(too_many.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(too_deep.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(above.status, StatusCode::UNPROCESSABLE_ENTITY);
    let summary = read(&alice, &format!("{REPO}/issues/{}", parent.number)).await;
    assert_eq!(summary["sub_issues_summary"]["total"], json!(100));
}

#[tokio::test]
async fn each_sub_issue_change_sends_sub_issues_to_both_repositories() {
    // Given a sub-issue of acme/private under a parent of acme/public, and a second parent
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let parent = issue(&alice, REPO, "parent").await;
    let next = issue(&alice, REPO, "next parent").await;
    let sub = issue(&alice, PRIVATE, "sub").await;

    // When alice adds it, moves it to the second parent and removes it there
    assert_eq!(
        add_sub(&alice, &parent, &sub).await.status,
        StatusCode::CREATED
    );
    let moved = alice
        .post(
            &format!("{REPO}/issues/{}/sub_issues", next.number),
            &json!({"sub_issue_id": sub.id, "replace_parent": true}),
        )
        .await;
    assert_eq!(moved.status, StatusCode::CREATED);
    let removed = alice
        .call_json(
            Method::DELETE,
            &format!("{REPO}/issues/{}/sub_issue", next.number),
            &json!({"sub_issue_id": sub.id}),
        )
        .await;
    assert_eq!(removed.status, StatusCode::OK);

    // Then each parent's repository gets the sub-issue actions and the sub-issue's the parent actions
    let all = server.deliveries_in_queue_order().await;
    let sub_added = sent(&all, "sub_issues", "sub_issue_added");
    let parent_added = sent(&all, "sub_issues", "parent_issue_added");
    let sub_removed = sent(&all, "sub_issues", "sub_issue_removed");
    let parent_removed = sent(&all, "sub_issues", "parent_issue_removed");
    let parents = |events: &[(String, Value)]| -> Vec<(String, Value)> {
        events
            .iter()
            .map(|(repo, p)| (repo.clone(), p["parent_issue_id"].clone()))
            .collect()
    };
    assert_eq!(
        parents(&sub_added),
        [
            ("acme/public".to_owned(), json!(parent.id)),
            ("acme/public".to_owned(), json!(next.id))
        ]
    );
    assert_eq!(
        parents(&parent_added),
        [
            ("acme/private".to_owned(), json!(parent.id)),
            ("acme/private".to_owned(), json!(next.id))
        ]
    );
    assert_eq!(
        parents(&sub_removed),
        [
            ("acme/public".to_owned(), json!(parent.id)),
            ("acme/public".to_owned(), json!(next.id))
        ]
    );
    assert_eq!(parents(&parent_removed).len(), 2);
    let (_, first) = &sub_added[0];
    assert_eq!(
        first["parent_issue"]["sub_issues_summary"]["total"],
        json!(1)
    );
    assert_eq!(first["sender"]["id"], json!(ALICE_ID));
    for member in ["sub_issue_id", "sub_issue", "sub_issue_repo"] {
        assert!(first.get(member).is_none(), "{member} of a private issue");
    }
    let (_, on_sub) = &parent_added[0];
    assert_eq!(on_sub["sub_issue_id"], json!(sub.id));
    assert_eq!(
        on_sub["parent_issue_repo"]["full_name"],
        json!("acme/public")
    );
    assert!(on_sub["sub_issue"]["parent_issue_url"].is_string());
    let (_, gone) = &sub_removed[0];
    assert_eq!(
        gone["parent_issue"]["sub_issues_summary"]["total"],
        json!(0)
    );
    let (_, left) = &parent_removed[0];
    assert!(left["sub_issue"].get("parent_issue_url").is_none());
}

#[tokio::test]
async fn a_sub_issue_of_the_same_repository_is_named_on_both_sides_of_each_delivery() {
    // Given a parent and an issue of acme/public
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let parent = issue(&alice, REPO, "parent").await;
    let sub = issue(&alice, REPO, "sub").await;

    // When alice adds the issue as a sub-issue and removes it
    assert_eq!(
        add_sub(&alice, &parent, &sub).await.status,
        StatusCode::CREATED
    );
    let removed = alice
        .call_json(
            Method::DELETE,
            &format!("{REPO}/issues/{}/sub_issue", parent.number),
            &json!({"sub_issue_id": sub.id}),
        )
        .await;
    assert_eq!(removed.status, StatusCode::OK);

    // Then each of the four deliveries names both issues and the other side's repository,
    // and passes the described schema
    let all = server.deliveries_in_queue_order().await;
    for (action, other) in [
        ("sub_issue_added", "sub_issue_repo"),
        ("sub_issue_removed", "sub_issue_repo"),
        ("parent_issue_added", "parent_issue_repo"),
        ("parent_issue_removed", "parent_issue_repo"),
    ] {
        let events = sent(&all, "sub_issues", action);
        assert_eq!(events.len(), 1, "{action}");
        let (to, p) = &events[0];
        assert_eq!(to, "acme/public", "{action}");
        assert_eq!(p["sub_issue_id"], json!(sub.id), "{action}");
        assert_eq!(p["sub_issue"]["id"], json!(sub.id), "{action}");
        assert_eq!(p["parent_issue_id"], json!(parent.id), "{action}");
        assert_eq!(p["parent_issue"]["id"], json!(parent.id), "{action}");
        assert_eq!(p[other]["full_name"], json!("acme/public"), "{action}");
    }
}

async fn block(gh: &GoGithub, blocked: &Made, by: i64) -> Answer {
    gh.post(
        &format!("{REPO}/issues/{}/dependencies/blocked_by", blocked.number),
        &json!({"issue_id": by}),
    )
    .await
}

#[tokio::test]
async fn a_dependency_lists_on_both_issues_and_counts_only_open_ones() {
    // Given an issue blocked by an open issue and by one of another repository that is closed
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let blocked = issue(&alice, REPO, "blocked").await;
    let open = issue(&alice, REPO, "open").await;
    let done = issue(&alice, PRIVATE, "done").await;
    let added = block(&alice, &blocked, open.id).await;
    assert_eq!(
        block(&alice, &blocked, done.id).await.status,
        StatusCode::CREATED
    );
    let closed = alice
        .call_json(
            Method::PATCH,
            &format!("{PRIVATE}/issues/{}", done.number),
            &json!({"state": "closed"}),
        )
        .await;
    assert_eq!(closed.status, StatusCode::OK);

    // When alice reads both lists and the summaries
    let by = read(
        &alice,
        &format!("{REPO}/issues/{}/dependencies/blocked_by", blocked.number),
    )
    .await;
    let blocking = read(
        &alice,
        &format!("{PRIVATE}/issues/{}/dependencies/blocking", done.number),
    )
    .await;
    let summary = read(&alice, &format!("{REPO}/issues/{}", blocked.number)).await;
    let of_done = read(&alice, &format!("{PRIVATE}/issues/{}", done.number)).await;

    // Then the add answers the blocked issue, and the closed blocker counts only in the total
    assert_eq!(added.status, StatusCode::CREATED);
    assert_eq!(added.json()["id"], json!(blocked.id));
    assert_eq!(
        added.json()["issue_dependencies_summary"],
        json!({"blocked_by": 1, "total_blocked_by": 1, "blocking": 0, "total_blocking": 0})
    );
    assert_eq!(ids(&by), [open.id, done.id]);
    assert_eq!(ids(&blocking), [blocked.id]);
    assert_eq!(
        summary["issue_dependencies_summary"],
        json!({"blocked_by": 1, "total_blocked_by": 2, "blocking": 0, "total_blocking": 0})
    );
    assert_eq!(
        of_done["issue_dependencies_summary"],
        json!({"blocked_by": 0, "total_blocked_by": 0, "blocking": 1, "total_blocking": 1})
    );
    let bob = client(&server, BOB_TOKEN);
    let seen = read(
        &bob,
        &format!("{REPO}/issues/{}/dependencies/blocked_by", blocked.number),
    )
    .await;
    assert_eq!(ids(&seen), [open.id]);

    // When the open blocker is removed
    let removed = alice
        .call(
            Method::DELETE,
            &format!(
                "{REPO}/issues/{}/dependencies/blocked_by/{}",
                blocked.number, open.id
            ),
        )
        .await;

    // Then the answer is the blocked issue without it
    assert_eq!(removed.status, StatusCode::OK);
    assert_eq!(
        removed.json()["issue_dependencies_summary"],
        json!({"blocked_by": 0, "total_blocked_by": 1, "blocking": 0, "total_blocking": 0})
    );
    let open_blocks = read(
        &alice,
        &format!("{REPO}/issues/{}/dependencies/blocking", open.number),
    )
    .await;
    assert_eq!(open_blocks, json!([]));
}

#[tokio::test]
async fn a_dependency_write_refuses_itself_a_repeat_and_a_cycle() {
    // Given a blocked by b, and b blocked by c
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let a = issue(&alice, REPO, "a").await;
    let b = issue(&alice, REPO, "b").await;
    let c = issue(&alice, REPO, "c").await;
    assert_eq!(block(&alice, &a, b.id).await.status, StatusCode::CREATED);
    assert_eq!(block(&alice, &b, c.id).await.status, StatusCode::CREATED);
    let bob = client(&server, BOB_TOKEN);

    // When alice adds what GitHub refuses, and a reader adds a dependency
    let itself = block(&alice, &a, a.id).await;
    let repeat = block(&alice, &a, b.id).await;
    let direct = block(&alice, &b, a.id).await;
    let around = block(&alice, &c, a.id).await;
    let unknown = block(&alice, &a, 999_999_999).await;
    let by_reader = block(&bob, &c, b.id).await;
    let anonymous = block(&GoGithub::new(&server), &c, b.id).await;
    let hidden = bob
        .post(
            &format!("{PRIVATE}/issues/{}/dependencies/blocked_by", c.number),
            &json!({"issue_id": b.id}),
        )
        .await;
    let not_there = alice
        .call(
            Method::DELETE,
            &format!(
                "{REPO}/issues/{}/dependencies/blocked_by/{}",
                a.number, c.id
            ),
        )
        .await;

    // Then each is refused and nothing changes
    for (answer, status) in [
        (&itself, StatusCode::UNPROCESSABLE_ENTITY),
        (&repeat, StatusCode::UNPROCESSABLE_ENTITY),
        (&direct, StatusCode::UNPROCESSABLE_ENTITY),
        (&around, StatusCode::UNPROCESSABLE_ENTITY),
        (&unknown, StatusCode::NOT_FOUND),
        (&by_reader, StatusCode::FORBIDDEN),
        (&anonymous, StatusCode::UNAUTHORIZED),
        (&hidden, StatusCode::NOT_FOUND),
        (&not_there, StatusCode::NOT_FOUND),
    ] {
        assert_eq!(answer.status, status, "{}", answer.json());
    }
    let of_c = read(&alice, &format!("{REPO}/issues/{}", c.number)).await;
    assert_eq!(
        of_c["issue_dependencies_summary"],
        json!({"blocked_by": 0, "total_blocked_by": 0, "blocking": 1, "total_blocking": 1})
    );
}

#[tokio::test]
async fn each_dependency_change_sends_issue_dependencies_to_both_repositories() {
    // Given an issue of acme/public and one of acme/private
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let blocked = issue(&alice, REPO, "blocked").await;
    let blocking = issue(&alice, PRIVATE, "blocking").await;

    // When alice adds the dependency and removes it
    assert_eq!(
        block(&alice, &blocked, blocking.id).await.status,
        StatusCode::CREATED
    );
    let removed = alice
        .call(
            Method::DELETE,
            &format!(
                "{REPO}/issues/{}/dependencies/blocked_by/{}",
                blocked.number, blocking.id
            ),
        )
        .await;
    assert_eq!(removed.status, StatusCode::OK);

    // Then the blocked issue's repository gets blocked_by actions and the other blocking actions
    let all = server.deliveries_in_queue_order().await;
    for action in ["blocked_by_added", "blocked_by_removed"] {
        let events = sent(&all, "issue_dependencies", action);
        assert_eq!(events.len(), 1, "{action}");
        let (to, p) = &events[0];
        assert_eq!(to, "acme/public", "{action}");
        assert_eq!(p["blocked_issue_id"], json!(blocked.id), "{action}");
        for member in ["blocking_issue_id", "blocking_issue", "blocking_issue_repo"] {
            assert!(
                p.get(member).is_none(),
                "{action}: {member} of a private issue"
            );
        }
    }
    for action in ["blocking_added", "blocking_removed"] {
        let events = sent(&all, "issue_dependencies", action);
        assert_eq!(events.len(), 1, "{action}");
        let (to, p) = &events[0];
        assert_eq!(to, "acme/private", "{action}");
        assert_eq!(p["blocked_issue_id"], json!(blocked.id), "{action}");
        assert_eq!(p["blocking_issue_id"], json!(blocking.id), "{action}");
        assert_eq!(p["blocked_issue_repo"]["full_name"], json!("acme/public"));
    }
    let (_, added) = &sent(&all, "issue_dependencies", "blocked_by_added")[0];
    assert_eq!(
        added["blocked_issue"]["issue_dependencies_summary"]["total_blocked_by"],
        json!(1)
    );
}

async fn relate(gh: &GoGithub, repo: &str, number: i64, other: i64) -> Answer {
    gh.post(
        &format!("{repo}/issues/{number}/relates_to"),
        &json!({"issue_id": other}),
    )
    .await
}

#[tokio::test]
async fn a_related_issue_lists_on_both_sides_and_either_side_removes_it() {
    // Given three issues
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let a = issue(&alice, REPO, "a").await;
    let b = issue(&alice, REPO, "b").await;
    let c = issue(&alice, PRIVATE, "c").await;

    // When a is related to b and to c, and refused relations are tried
    let added = relate(&alice, REPO, a.number, b.id).await;
    assert_eq!(
        relate(&alice, REPO, a.number, c.id).await.status,
        StatusCode::CREATED
    );
    let itself = relate(&alice, REPO, a.number, a.id).await;
    let reverse = relate(&alice, REPO, b.number, a.id).await;
    let unknown = relate(&alice, REPO, a.number, 999_999_999).await;
    let bob = client(&server, BOB_TOKEN);
    let by_reader = relate(&bob, REPO, b.number, c.id).await;

    // Then both sides list the relation
    assert_eq!(added.status, StatusCode::CREATED);
    assert_eq!(added.json()["id"], json!(a.id));
    assert_eq!(itself.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reverse.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert_eq!(by_reader.status, StatusCode::FORBIDDEN);
    let of_a = read(&alice, &format!("{REPO}/issues/{}/relates_to", a.number)).await;
    let of_b = read(&alice, &format!("{REPO}/issues/{}/relates_to", b.number)).await;
    let of_c = read(&alice, &format!("{PRIVATE}/issues/{}/relates_to", c.number)).await;
    assert_eq!(ids(&of_a), [b.id, c.id]);
    assert_eq!(ids(&of_b), [a.id]);
    assert_eq!(ids(&of_c), [a.id]);
    let seen = read(&bob, &format!("{REPO}/issues/{}/relates_to", a.number)).await;
    assert_eq!(ids(&seen), [b.id]);

    // When b removes the relation that a added
    let removed = alice
        .call(
            Method::DELETE,
            &format!("{REPO}/issues/{}/relates_to/{}", b.number, a.id),
        )
        .await;
    let again = alice
        .call(
            Method::DELETE,
            &format!("{REPO}/issues/{}/relates_to/{}", a.number, b.id),
        )
        .await;

    // Then it is gone from both sides
    assert_eq!(removed.status, StatusCode::OK);
    assert_eq!(removed.json()["id"], json!(b.id));
    assert_eq!(again.status, StatusCode::NOT_FOUND);
    let of_a = read(&alice, &format!("{REPO}/issues/{}/relates_to", a.number)).await;
    let of_b = read(&alice, &format!("{REPO}/issues/{}/relates_to", b.number)).await;
    assert_eq!(ids(&of_a), [c.id]);
    assert_eq!(of_b, json!([]));
}

#[tokio::test]
async fn a_related_issue_sends_one_delivery_in_one_repository_and_one_to_each_across_two() {
    // Given two issues of acme/public and one of acme/private
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let a = issue(&alice, REPO, "a").await;
    let b = issue(&alice, REPO, "b").await;
    let c = issue(&alice, PRIVATE, "c").await;

    // When a is related to b and to c, and both relations are removed
    assert_eq!(
        relate(&alice, REPO, a.number, b.id).await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        relate(&alice, REPO, a.number, c.id).await.status,
        StatusCode::CREATED
    );
    for other in [b.id, c.id] {
        let removed = alice
            .call(
                Method::DELETE,
                &format!("{REPO}/issues/{}/relates_to/{other}", a.number),
            )
            .await;
        assert_eq!(removed.status, StatusCode::OK);
    }

    // Then a relation in one repository sends both issues once, and one across two repositories
    // sends each repository only its own issue
    let all = server.deliveries_in_queue_order().await;
    for action in ["relates_to_added", "relates_to_removed"] {
        let events = sent(&all, "issue_relates_to", action);
        let shape: Vec<(String, Value, Value)> = events
            .iter()
            .map(|(repo, p)| {
                (
                    repo.clone(),
                    p["issue_id"].clone(),
                    p["related_issue_id"].clone(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("acme/public".to_owned(), json!(a.id), json!(b.id)),
                ("acme/public".to_owned(), json!(a.id), Value::Null),
                ("acme/private".to_owned(), json!(c.id), Value::Null),
            ],
            "{action}"
        );
        let (_, across) = &events[2];
        assert!(across.get("related_issue").is_none());
        assert_eq!(across["issue"]["id"], json!(c.id));
    }
}

#[tokio::test]
async fn deleting_a_repository_leaves_no_relationship_of_its_issues() {
    // Given an issue of acme/private that is a sub-issue, a blocker and a related issue of acme/public issues
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let parent = issue(&alice, REPO, "parent").await;
    let kept = issue(&alice, REPO, "kept").await;
    let doomed = issue(&alice, PRIVATE, "doomed").await;
    let child = issue(&alice, PRIVATE, "child").await;
    assert_eq!(
        add_sub(&alice, &parent, &doomed).await.status,
        StatusCode::CREATED
    );
    let under = alice
        .post(
            &format!("{PRIVATE}/issues/{}/sub_issues", child.number),
            &json!({"sub_issue_id": kept.id}),
        )
        .await;
    assert_eq!(under.status, StatusCode::CREATED);
    assert_eq!(
        block(&alice, &kept, doomed.id).await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        relate(&alice, REPO, kept.number, doomed.id).await.status,
        StatusCode::CREATED
    );

    // When the repository is deleted
    let gone = server.admin(Method::DELETE, PRIVATE, None).await;

    // Then no row of it is left and the issues of acme/public list nothing
    assert!(gone.status.is_success());
    let left = server
        .server
        .services()
        .store
        .view(|tx| {
            Ok((
                tx.table::<SubIssues>().len(),
                tx.table::<Dependencies>().len(),
                tx.table::<Relations>().len(),
            ))
        })
        .unwrap();
    assert_eq!(left, (0, 0, 0));
    let of_parent = read(&alice, &format!("{REPO}/issues/{}", parent.number)).await;
    assert_eq!(of_parent["sub_issues_summary"]["total"], json!(0));
    let of_kept = read(&alice, &format!("{REPO}/issues/{}", kept.number)).await;
    assert!(of_kept.get("parent_issue_url").is_none());
    assert_eq!(
        of_kept["issue_dependencies_summary"]["total_blocked_by"],
        json!(0)
    );
    let related = read(&alice, &format!("{REPO}/issues/{}/relates_to", kept.number)).await;
    assert_eq!(related, json!([]));
}

const PUBLIC_ONLY_TOKEN: &str = "ghs_publiconlyissues000000000000000000";
const METADATA_TOKEN: &str = "ghs_metadataonlyrelations0000000000000";

fn installation_token(server: &TestServer, token: &str, permissions: &[(&str, Access)]) {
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
                kind: TokenKind::Installation,
                app_id: Some(APP_ID),
                installation_id: Some(INSTALLATION_ID),
                user_id: None,
                repo_ids: None,
                permissions: permissions
                    .iter()
                    .map(|(name, access)| ((*name).to_owned(), *access))
                    .collect::<BTreeMap<_, _>>(),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: now,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("add the installation token: {e:?}"));
}

#[tokio::test]
async fn a_caller_that_cannot_see_a_repository_neither_reads_nor_moves_its_relationships() {
    // Given a public issue under a private parent, a public parent with a public and a private
    // sub-issue, and an installation that covers only acme/public
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let child = issue(&alice, REPO, "child").await;
    let secret = issue(&alice, PRIVATE, "secret parent").await;
    let under = alice
        .post(
            &format!("{PRIVATE}/issues/{}/sub_issues", secret.number),
            &json!({"sub_issue_id": child.id}),
        )
        .await;
    assert_eq!(under.status, StatusCode::CREATED);
    let parent = issue(&alice, REPO, "public parent").await;
    let shown = issue(&alice, REPO, "shown").await;
    let hidden = issue(&alice, PRIVATE, "hidden").await;
    assert_eq!(
        add_sub(&alice, &parent, &shown).await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        add_sub(&alice, &parent, &hidden).await.status,
        StatusCode::CREATED
    );
    installation_token(
        &server,
        PUBLIC_ONLY_TOKEN,
        &[("issues", Access::Write), ("metadata", Access::Read)],
    );
    let app = client(&server, PUBLIC_ONLY_TOKEN);

    // When the installation reads the child, moves it to the public parent, and places a
    // sub-issue next to the private one
    let read_child = read(&app, &format!("{REPO}/issues/{}", child.number)).await;
    let moved = app
        .post(
            &format!("{REPO}/issues/{}/sub_issues", parent.number),
            &json!({"sub_issue_id": child.id, "replace_parent": true}),
        )
        .await;
    let placed = app
        .call_json(
            Method::PATCH,
            &format!("{REPO}/issues/{}/sub_issues/priority", parent.number),
            &json!({"sub_issue_id": shown.id, "after_id": hidden.id}),
        )
        .await;

    // Then the child names no parent, and both writes are refused
    assert!(read_child.get("parent_issue_url").is_none());
    let parent_of_child = app
        .get(&format!("{REPO}/issues/{}/parent", child.number))
        .await;
    assert_eq!(parent_of_child.status, StatusCode::NOT_FOUND);
    assert_eq!(moved.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(placed.status, StatusCode::UNPROCESSABLE_ENTITY);
    let still = read(
        &alice,
        &format!("{PRIVATE}/issues/{}/sub_issues", secret.number),
    )
    .await;
    assert_eq!(ids(&still), [child.id]);
}

#[tokio::test]
async fn a_dependency_write_asks_for_sign_in_then_the_repository_then_the_grant() {
    // Given an issue of each repository, and installations that cover only acme/public, one
    // without the issues grant
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let parent = issue(&alice, REPO, "public").await;
    let shown = issue(&alice, REPO, "shown").await;
    let secret = issue(&alice, PRIVATE, "secret").await;
    installation_token(
        &server,
        PUBLIC_ONLY_TOKEN,
        &[("issues", Access::Write), ("metadata", Access::Read)],
    );
    installation_token(&server, METADATA_TOKEN, &[("metadata", Access::Read)]);
    let app = client(&server, PUBLIC_ONLY_TOKEN);

    assert_eq!(
        block(&alice, &parent, shown.id).await.status,
        StatusCode::CREATED
    );
    let metadata = client(&server, METADATA_TOKEN);
    let anonymous = GoGithub::new(&server);
    archive(&server, PUBLIC_REPO_ID);
    archive(&server, PRIVATE_REPO_ID);
    let writes = |repo: &str, number: i64| {
        [
            (
                Method::POST,
                format!("{repo}/issues/{number}/dependencies/blocked_by"),
            ),
            (
                Method::DELETE,
                format!(
                    "{repo}/issues/{number}/dependencies/blocked_by/{}",
                    shown.id
                ),
            ),
        ]
    };

    for (method, path) in writes(REPO, parent.number) {
        // When each dependency write on the archived acme/public comes from an anonymous
        // caller, an installation without the issues grant and one with it
        let body = json!({"issue_id": shown.id});
        let unsigned = anonymous.call_json(method.clone(), &path, &body).await;
        let denied = metadata.call_json(method.clone(), &path, &body).await;
        let refused = app.call_json(method.clone(), &path, &body).await;

        // Then sign-in comes first, the grant second, and the archive last
        assert_eq!(unsigned.status, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert!(
            denied
                .header("x-accepted-github-permissions")
                .contains("issues=write"),
            "{method} {path}"
        );
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert!(
            refused.header("x-accepted-github-permissions").is_empty(),
            "{method} {path}"
        );
    }
    for (method, path) in writes(PRIVATE, secret.number) {
        // When the installation that covers only acme/public, and an anonymous caller, write
        // in the archived acme/private
        let body = json!({"issue_id": shown.id});
        let hidden = app.call_json(method.clone(), &path, &body).await;
        let unsigned = anonymous.call_json(method.clone(), &path, &body).await;

        // Then the repository is not found, and the anonymous caller must sign in first
        assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{method} {path}");
        assert_eq!(unsigned.status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
    let still = read(
        &alice,
        &format!("{REPO}/issues/{}/dependencies/blocked_by", parent.number),
    )
    .await;
    assert_eq!(ids(&still), [shown.id]);
}

fn archive(server: &TestServer, repo_id: i64) {
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let repo = tx
                .table::<Repos>()
                .get(repo_id)
                .cloned()
                .ok_or_else(hubdouble_model::ApiError::not_found)?;
            let mut archived: Repo = Repo::clone(&repo);
            archived.archived = true;
            tx.table_mut::<Repos>().replace(Arc::new(archived))?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("archive the repository: {e}"));
}

#[tokio::test]
async fn a_sub_issue_of_another_repository_needs_triage_there_to_be_added_or_removed() {
    // Given carol, who triages acme/team and only reads acme/private, an issue of each, and
    // an issue of acme/private under an issue of acme/team
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let carol = client(&server, CAROL_TOKEN);
    let parent = issue(&alice, TEAM, "parent").await;
    let read_only = issue(&alice, PRIVATE, "read only").await;
    let attached = issue(&alice, PRIVATE, "attached").await;
    let own = issue(&alice, TEAM, "own").await;
    let path = format!("{TEAM}/issues/{}/sub_issues", parent.number);
    let by_alice = alice
        .post(&path, &json!({"sub_issue_id": attached.id}))
        .await;
    assert_eq!(by_alice.status, StatusCode::CREATED);

    // When carol adds the acme/private issue, removes the attached one, and adds the acme/team one
    let added = carol
        .post(&path, &json!({"sub_issue_id": read_only.id}))
        .await;
    let removed = carol
        .call_json(
            Method::DELETE,
            &format!("{TEAM}/issues/{}/sub_issue", parent.number),
            &json!({"sub_issue_id": attached.id}),
        )
        .await;
    let same_repository = carol.post(&path, &json!({"sub_issue_id": own.id})).await;
    let foreign = issue(&alice, OWN, "of another owner").await;
    let other_owner = carol
        .post(&path, &json!({"sub_issue_id": foreign.id}))
        .await;
    installation_token(
        &server,
        PUBLIC_ONLY_TOKEN,
        &[("issues", Access::Write), ("metadata", Access::Read)],
    );
    let app = client(&server, PUBLIC_ONLY_TOKEN);
    let public_parent = issue(&alice, REPO, "public parent").await;
    let outside_selection = app
        .post(
            &format!("{REPO}/issues/{}/sub_issues", public_parent.number),
            &json!({"sub_issue_id": own.id}),
        )
        .await;

    // Then only the issue of the repository she triages changes, an issue of another owner is
    // invalid whatever her access to it, and an installation that does not cover acme/team is
    // told which grant it lacks there
    assert_eq!(added.status, StatusCode::FORBIDDEN);
    assert_eq!(removed.status, StatusCode::FORBIDDEN);
    assert_eq!(same_repository.status, StatusCode::CREATED);
    assert_eq!(other_owner.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(outside_selection.status, StatusCode::FORBIDDEN);
    assert!(
        outside_selection
            .header("x-accepted-github-permissions")
            .contains("issues=write")
    );
    let listed = read(
        &alice,
        &format!("{TEAM}/issues/{}/sub_issues", parent.number),
    )
    .await;
    assert_eq!(ids(&listed), [attached.id, own.id]);
}

#[tokio::test]
async fn a_pull_request_takes_no_dependency_and_no_related_issue() {
    // Given an issue and the pull request numbered 1 of acme/public
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let plain = issue(&alice, REPO, "issue").await;
    let pull = read(&alice, &format!("{REPO}/issues/1")).await;
    let pull = Made {
        id: number_of(&pull["id"]),
        number: 1,
    };

    // When alice links the two either way round
    let blocked_by_pull = block(&alice, &plain, pull.id).await;
    let pull_blocked = block(&alice, &pull, plain.id).await;
    let related_to_pull = relate(&alice, REPO, plain.number, pull.id).await;
    let pull_related = relate(&alice, REPO, pull.number, plain.id).await;

    // Then each is invalid, and the pull request lists nothing
    for answer in [
        &blocked_by_pull,
        &pull_blocked,
        &related_to_pull,
        &pull_related,
    ] {
        assert_eq!(
            answer.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            answer.json()
        );
    }
    for list in [
        "dependencies/blocked_by",
        "dependencies/blocking",
        "relates_to",
    ] {
        let listed = read(&alice, &format!("{REPO}/issues/1/{list}")).await;
        assert_eq!(listed, json!([]), "{list}");
    }
    let parent = alice.get(&format!("{REPO}/issues/1/parent")).await;
    assert_eq!(parent.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn replace_parent_leaves_a_parent_in_an_archived_repository() {
    // Given a public issue under a parent in acme/private, which is then archived
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let child = issue(&alice, REPO, "child").await;
    let old = issue(&alice, PRIVATE, "old parent").await;
    let next = issue(&alice, REPO, "next parent").await;
    let under = alice
        .post(
            &format!("{PRIVATE}/issues/{}/sub_issues", old.number),
            &json!({"sub_issue_id": child.id}),
        )
        .await;
    assert_eq!(under.status, StatusCode::CREATED);
    archive(&server, PRIVATE_REPO_ID);

    // When an admin of both moves the child to a parent in acme/public
    let moved = alice
        .post(
            &format!("{REPO}/issues/{}/sub_issues", next.number),
            &json!({"sub_issue_id": child.id, "replace_parent": true}),
        )
        .await;

    // Then it is refused and the child keeps its archived parent
    assert_eq!(moved.status, StatusCode::UNPROCESSABLE_ENTITY);
    let parent = read(&alice, &format!("{REPO}/issues/{}/parent", child.number)).await;
    assert_eq!(parent["id"], json!(old.id));
}

#[tokio::test]
async fn relationships_in_a_personal_repository_send_deliveries_without_an_organization() {
    // Given an App installed on alice's account and two issues of alice/own
    let permissions = json!({"issues": "read", "metadata": "read"});
    let server = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "repository", "id": OWN_REPO_ID, "owner": ALICE, "name": "own",
                      "visibility": "public", "has_issues": true,
                      "files": {"README.md": "# own\n"}}),
        )
        .entry(
            json!({"kind": "app", "id": PERSONAL_APP_ID, "slug": "personal-app", "owner": ALICE,
                      "public_key": APP_PUBLIC_KEY,
                      "webhook": {"url": format!("{{{{env \"{WEBHOOK_URL_ENV}\"}}}}"),
                                  "secret": WEBHOOK_SECRET},
                      "permissions": permissions,
                      "events": ["sub_issues", "issue_dependencies", "issue_relates_to"]}),
        )
        .entry(
            json!({"kind": "installation", "id": PERSONAL_INSTALLATION_ID,
                      "app": "personal-app", "account": ALICE,
                      "repository_selection": "all", "permissions": permissions}),
        )
        .start()
        .await;
    let alice = client(&server, ALICE_TOKEN);
    let a = issue(&alice, OWN, "a").await;
    let b = issue(&alice, OWN, "b").await;

    // When alice relates them and makes one block the other
    assert_eq!(
        relate(&alice, OWN, a.number, b.id).await.status,
        StatusCode::CREATED
    );
    let blocked = alice
        .post(
            &format!("{OWN}/issues/{}/dependencies/blocked_by", a.number),
            &json!({"issue_id": b.id}),
        )
        .await;
    assert_eq!(blocked.status, StatusCode::CREATED);

    // Then each delivery carries no organization and passes the described schema
    let all = server.deliveries_in_queue_order().await;
    let personal: Vec<Value> = all
        .iter()
        .filter(|d| d.header("x-github-hook-installation-target-id") == PERSONAL_APP_ID.to_string())
        .map(|d| {
            let p = d.json();
            let event = d.header("x-github-event");
            let action = p["action"].as_str().unwrap_or_default();
            if let Err(errors) = webhook_payload(event, Some(action), &p) {
                panic!("{event}.{action} breaks the described schema: {errors:?}");
            }
            p
        })
        .collect();
    let actions: Vec<Value> = personal.iter().map(|p| p["action"].clone()).collect();
    assert_eq!(
        actions,
        [
            json!("relates_to_added"),
            json!("blocked_by_added"),
            json!("blocking_added")
        ]
    );
    assert!(personal.iter().all(|p| p.get("organization").is_none()));
}

fn relationship_calls(issue: &Made, other: &Made) -> Vec<(Method, String, Value)> {
    let n = issue.number;
    let id = other.id;
    let sub = json!({"sub_issue_id": id});
    let by = json!({"issue_id": id});
    let none = json!({});
    vec![
        (Method::GET, format!("issues/{n}/sub_issues"), none.clone()),
        (Method::POST, format!("issues/{n}/sub_issues"), sub.clone()),
        (Method::DELETE, format!("issues/{n}/sub_issue"), sub),
        (
            Method::PATCH,
            format!("issues/{n}/sub_issues/priority"),
            json!({"sub_issue_id": id, "after_id": id}),
        ),
        (Method::GET, format!("issues/{n}/parent"), none.clone()),
        (
            Method::GET,
            format!("issues/{n}/dependencies/blocked_by"),
            none.clone(),
        ),
        (
            Method::POST,
            format!("issues/{n}/dependencies/blocked_by"),
            by.clone(),
        ),
        (
            Method::DELETE,
            format!("issues/{n}/dependencies/blocked_by/{id}"),
            none.clone(),
        ),
        (
            Method::GET,
            format!("issues/{n}/dependencies/blocking"),
            none.clone(),
        ),
        (Method::GET, format!("issues/{n}/relates_to"), none.clone()),
        (Method::POST, format!("issues/{n}/relates_to"), by),
        (Method::DELETE, format!("issues/{n}/relates_to/{id}"), none),
    ]
}

#[tokio::test]
async fn every_relationship_route_hides_an_unseen_repository_and_needs_an_issues_grant() {
    // Given an issue of each repository with a sub-issue, a blocker and a related issue, a
    // reader who cannot see acme/private, and an installation on acme/public with metadata only
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let mut ids_of = Vec::new();
    for repo in [REPO, PRIVATE] {
        let issue_of = issue(&alice, repo, "issue").await;
        let other = issue(&alice, repo, "other").await;
        let path = format!("{repo}/issues/{}", issue_of.number);
        let made = [
            alice
                .post(
                    &format!("{path}/sub_issues"),
                    &json!({"sub_issue_id": other.id}),
                )
                .await,
            alice
                .post(
                    &format!("{path}/dependencies/blocked_by"),
                    &json!({"issue_id": other.id}),
                )
                .await,
            alice
                .post(
                    &format!("{path}/relates_to"),
                    &json!({"issue_id": other.id}),
                )
                .await,
        ];
        for answer in made {
            assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.json());
        }
        ids_of.push((issue_of, other));
    }
    installation_token(&server, METADATA_TOKEN, &[("metadata", Access::Read)]);
    let metadata = client(&server, METADATA_TOKEN);
    let bob = client(&server, BOB_TOKEN);
    let (public_issue, public_other) = &ids_of[0];
    let (private_issue, private_other) = &ids_of[1];
    let hidden_calls = relationship_calls(private_issue, private_other);
    let denied_calls = relationship_calls(public_issue, public_other);
    assert_eq!(hidden_calls.len(), 12);

    for ((method, hidden_path, body), (_, denied_path, _)) in
        hidden_calls.into_iter().zip(denied_calls)
    {
        // When the reader calls the route on acme/private and the installation on acme/public
        let hidden = bob
            .call_json(method.clone(), &format!("{PRIVATE}/{hidden_path}"), &body)
            .await;
        let denied = metadata
            .call_json(method.clone(), &format!("{REPO}/{denied_path}"), &body)
            .await;

        // Then the first finds no repository and the second lacks the issues grant
        assert_eq!(
            hidden.status,
            StatusCode::NOT_FOUND,
            "{method} {hidden_path}"
        );
        assert_eq!(
            denied.status,
            StatusCode::FORBIDDEN,
            "{method} {denied_path}"
        );
        assert!(
            denied
                .header("x-accepted-github-permissions")
                .contains("issues="),
            "{method} {denied_path}"
        );
    }
}

#[tokio::test]
async fn a_sub_issue_in_an_archived_repository_is_neither_added_nor_removed() {
    // Given an issue of acme/team under a parent of acme/public, another issue of acme/team,
    // and acme/team archived
    let server = start().await;
    let alice = client(&server, ALICE_TOKEN);
    let parent = issue(&alice, REPO, "parent").await;
    let attached = issue(&alice, TEAM, "attached").await;
    let loose = issue(&alice, TEAM, "loose").await;
    assert_eq!(
        add_sub(&alice, &parent, &attached).await.status,
        StatusCode::CREATED
    );
    archive(&server, TEAM_REPO_ID);

    // When an admin of both adds the loose issue and removes the attached one
    let added = add_sub(&alice, &parent, &loose).await;
    let removed = alice
        .call_json(
            Method::DELETE,
            &format!("{REPO}/issues/{}/sub_issue", parent.number),
            &json!({"sub_issue_id": attached.id}),
        )
        .await;

    // Then both get the archive refusal with the operation's documentation link, and the
    // parent keeps its one sub-issue
    assert_eq!(added.status, StatusCode::FORBIDDEN);
    assert!(
        added.json()["documentation_url"]
            .as_str()
            .is_some_and(|u| u.ends_with("#add-sub-issue"))
    );
    assert_eq!(removed.status, StatusCode::FORBIDDEN);
    assert!(
        removed.json()["documentation_url"]
            .as_str()
            .is_some_and(|u| u.ends_with("#remove-sub-issue"))
    );
    let listed = read(
        &alice,
        &format!("{REPO}/issues/{}/sub_issues", parent.number),
    )
    .await;
    assert_eq!(ids(&listed), [attached.id]);
}
