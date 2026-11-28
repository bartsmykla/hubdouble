use http::{Method, StatusCode};
use hubdouble_testkit::fixture::{self, ALICE_TOKEN};
use hubdouble_testkit::{GoGithub, TestServer};
use serde_json::{Value, json};

const REPO: &str = "repos/acme/public";

async fn server() -> TestServer {
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for mut entry in fixture::seed() {
        if entry["kind"] == "repository" && entry["name"] == fixture::PUBLIC_REPO {
            entry["collaborators"] = json!([{"login": "bob", "permission": "write"}]);
        }
        builder = builder.entry(entry);
    }
    builder
        .entry(json!({"kind": "team", "org": "acme", "name": "Reviewers",
            "privacy": "closed", "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/public", "permission": "write"}]}))
        .entry(json!({"kind": "team", "org": "acme", "name": "Core",
            "parent": "reviewers", "members": [{"login": "bob"}],
            "repositories": [{"repository": "acme/public", "permission": "write"}]}))
        .start()
        .await
}

fn alice(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(ALICE_TOKEN)
}

async fn call(client: &GoGithub, method: Method, path: &str, body: &Value) -> Value {
    let answer = client.call_json(method, path, body).await;
    assert!(answer.status.is_success(), "{path}: {}", answer.json());
    answer.json()
}

async fn get(client: &GoGithub, path: &str) -> Value {
    let answer = client.get(path).await;
    assert_eq!(answer.status, StatusCode::OK, "{path}: {}", answer.json());
    answer.json()
}

async fn open(client: &GoGithub) -> i64 {
    let opened = call(
        client,
        Method::POST,
        &format!("{REPO}/pulls"),
        &json!({"title": "feature", "head": "feature", "base": "main"}),
    )
    .await;
    opened["number"].as_i64().unwrap_or_default()
}

async fn request_teams(client: &GoGithub, number: i64) {
    call(
        client,
        Method::POST,
        &format!("{REPO}/pulls/{number}/requested_reviewers"),
        &json!({"team_reviewers": ["reviewers", "core"]}),
    )
    .await;
}

fn team<'a>(teams: &'a Value, slug: &str) -> &'a Value {
    teams
        .as_array()
        .and_then(|teams| teams.iter().find(|t| t["slug"] == slug))
        .unwrap_or_else(|| panic!("no team {slug} in {teams}"))
}

#[tokio::test]
async fn a_list_entry_gives_each_requested_team_its_parent_and_the_pull_request_does_not() {
    // Given an open pull request with reviews requested from a team and its child team
    let server = server().await;
    let alice = alice(&server);
    let number = open(&alice).await;
    request_teams(&alice, number).await;
    // When alice lists the pull requests and reads the one pull request
    let listed = get(&alice, &format!("{REPO}/pulls")).await;
    let read = get(&alice, &format!("{REPO}/pulls/{number}")).await;
    // Then a list entry has the parent of each team, null for a team without one
    let teams = &listed[0]["requested_teams"];
    assert_eq!(team(teams, "reviewers")["parent"], Value::Null);
    let parent = &team(teams, "core")["parent"];
    assert_eq!(parent["slug"], "reviewers");
    assert!(parent.get("parent").is_none(), "{parent}");
    // And the pull request has no parent on its requested teams
    for slug in ["reviewers", "core"] {
        let requested = team(&read["requested_teams"], slug);
        assert!(requested.get("parent").is_none(), "{requested}");
    }
}
