#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails loudly on a broken fixture"
)]

use http::StatusCode;
use hubdouble_testkit::fixture::{self, ALICE_TOKEN};
use hubdouble_testkit::{Answer, GoGithub, TestServer};
use serde_json::{Value, json};

async fn server() -> TestServer {
    let mut builder = TestServer::builder()
        .frame(hubdouble_api::register_all)
        .entry(
            json!({"kind": "repository", "owner": "acme", "name": "empty",
                      "visibility": "public"}),
        )
        .entry(
            json!({"kind": "ruleset", "repository": "acme/public", "name": "keep main",
                      "target": "branch", "enforcement": "active", "bypass_actors": [],
                      "conditions": {"ref_name": {"include": ["~DEFAULT_BRANCH"], "exclude": []}},
                      "rules": [{"type": "deletion"}]}),
        );
    for entry in fixture::seed() {
        builder = builder.entry(entry);
    }
    builder.start().await
}

fn names(answer: &Answer) -> Vec<String> {
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.json());
    answer
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn the_branch_list_holds_each_branch_with_its_tip_and_protection() {
    // Given acme/public with main under a ruleset, develop at main and feature one commit ahead
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let main = client.get("repos/acme/public/branches/main").await.json();

    // When the branches are listed
    let listed = client.get("repos/acme/public/branches").await;

    // Then each short branch has its name, its tip with the commit URL and its protection, by name
    assert_eq!(names(&listed), ["develop", "feature", "main"]);
    let body = listed.json();
    let main_short = &body[2];
    assert_eq!(main_short["commit"]["sha"], main["commit"]["sha"]);
    let url = main_short["commit"]["url"].as_str().unwrap();
    assert!(
        url.ends_with(&format!(
            "/repos/acme/public/commits/{}",
            main["commit"]["sha"].as_str().unwrap()
        )),
        "{url}"
    );
    assert_eq!(main_short["protected"], true);
    assert_eq!(body[0]["protected"], false);
    assert_eq!(body[0]["commit"]["sha"], main["commit"]["sha"]);
    assert_ne!(body[1]["commit"]["sha"], main["commit"]["sha"]);
}

#[tokio::test]
async fn the_protected_filter_reads_its_value_as_rails_reads_a_boolean() {
    // Given acme/public, where only main is protected
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When the list is filtered with each value that live sharkdp/bat and BurntSushi/ripgrep read on 2026-12-03
    let mut got = Vec::new();
    for value in [
        "true", "1", "yes", "no", "t", "false", "0", "f", "FALSE", "",
    ] {
        let answer = client
            .get(&format!("repos/acme/public/branches?protected={value}"))
            .await;
        got.push((value, names(&answer)));
    }

    // Then a false value lists the unprotected branches, an empty value every branch and any other value the protected ones
    let only_main = vec!["main".to_owned()];
    let unprotected = vec!["develop".to_owned(), "feature".to_owned()];
    let every = vec![
        "develop".to_owned(),
        "feature".to_owned(),
        "main".to_owned(),
    ];
    let want = [
        ("true", &only_main),
        ("1", &only_main),
        ("yes", &only_main),
        ("no", &only_main),
        ("t", &only_main),
        ("false", &unprotected),
        ("0", &unprotected),
        ("f", &unprotected),
        ("FALSE", &unprotected),
        ("", &every),
    ];
    for ((value, names), (wanted_value, wanted)) in got.iter().zip(want) {
        assert_eq!(value, &wanted_value);
        assert_eq!(names, wanted, "protected={value}");
    }
}

#[tokio::test]
async fn the_branch_list_pages_with_a_link_header() {
    // Given acme/public with three branches
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When the second page of one branch is read
    let page = client
        .get("repos/acme/public/branches?per_page=1&page=2")
        .await;

    // Then it holds the second branch and links the pages around it
    assert_eq!(names(&page), ["feature"]);
    let link = page.header("link");
    assert!(link.contains("page=3>; rel=\"next\""), "{link}");
    assert!(link.contains("page=1>; rel=\"prev\""), "{link}");
}

#[tokio::test]
async fn an_empty_repository_lists_no_branch() {
    // Given a repository without a commit
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When its branches are listed
    let listed = client.get("repos/acme/empty/branches").await;

    // Then the list is empty
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(listed.json(), json!([]));
}

#[tokio::test]
async fn the_branches_whose_head_is_a_commit_are_listed_by_sha_or_by_name() {
    // Given main and develop at one commit and feature at another
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let main = client.get("repos/acme/public/branches/main").await.json();
    let main_sha = main["commit"]["sha"].as_str().unwrap().to_owned();
    let feature = client
        .get("repos/acme/public/branches/feature")
        .await
        .json();
    let feature_sha = feature["commit"]["sha"].as_str().unwrap().to_owned();

    // When the branches are asked for each head, by full and short SHA and by branch name, as live BurntSushi/ripgrep answered on 2026-12-03
    let at_main = client
        .get(&format!(
            "repos/acme/public/commits/{main_sha}/branches-where-head"
        ))
        .await;
    let at_short = client
        .get(&format!(
            "repos/acme/public/commits/{}/branches-where-head",
            main_sha[..5].to_ascii_uppercase()
        ))
        .await;
    let at_name = client
        .get("repos/acme/public/commits/feature/branches-where-head")
        .await;
    let at_parent = client
        .get("repos/acme/public/commits/feature%7E1/branches-where-head")
        .await;
    let at_head = client
        .get("repos/acme/public/commits/%40/branches-where-head")
        .await;
    let peeled = client
        .get("repos/acme/public/commits/feature%5E%7B%7D/branches-where-head")
        .await;
    let behind = client
        .get(&format!(
            "repos/acme/public/commits/{feature_sha}/branches-where-head"
        ))
        .await;

    // Then each answer holds the branches whose tip is that commit, as short branches
    assert_eq!(names(&at_main), ["develop", "main"]);
    assert_eq!(names(&at_short), ["develop", "main"]);
    assert_eq!(names(&at_name), ["feature"]);
    assert_eq!(names(&at_parent), ["develop", "main"]);
    assert_eq!(names(&at_head), ["develop", "main"]);
    assert_eq!(names(&peeled), ["feature"]);
    assert_eq!(names(&behind), ["feature"]);
    let body = at_main.json();
    assert_eq!(body[1]["protected"], true);
    assert_eq!(body[1]["commit"]["sha"], json!(main_sha));
}

#[tokio::test]
async fn a_branch_moved_off_a_commit_leaves_its_list() {
    // Given develop moved from main's tip to feature's tip
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let feature = client.get("repos/acme/public/commits/feature").await.json();
    let parent = feature["parents"][0]["sha"].as_str().unwrap().to_owned();
    let moved = client
        .call_json(
            http::Method::PATCH,
            "repos/acme/public/git/refs/heads/develop",
            &json!({"sha": feature["sha"]}),
        )
        .await;
    assert_eq!(moved.status, StatusCode::OK);

    // When the branches are asked for main's tip, the parent of feature
    let first = client
        .get(&format!(
            "repos/acme/public/commits/{parent}/branches-where-head"
        ))
        .await;

    // Then only main still has it as its head
    assert_eq!(names(&first), ["main"]);
}

#[tokio::test]
async fn an_unknown_commit_or_an_empty_repository_is_refused() {
    // Given acme/public and a repository without a commit
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When the branches are asked for a commit that does not exist, and in the empty repository
    let unknown = client
        .get("repos/acme/public/commits/0000000000000000000000000000000000000000/branches-where-head")
        .await;
    let trailing = client
        .get("repos/acme/public/commits/main%7E0%C3%A9/branches-where-head")
        .await;
    let empty = client
        .get("repos/acme/empty/commits/main/branches-where-head")
        .await;

    // Then the first is 422 without errors, as live BurntSushi/ripgrep answered on 2026-12-03, and the second 409
    assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(trailing.status, StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = unknown.json();
    assert!(body.get("errors").is_none(), "{body}");
    assert!(
        body["documentation_url"]
            .as_str()
            .unwrap()
            .ends_with("#list-branches-for-head-commit")
    );
    assert_eq!(empty.status, StatusCode::CONFLICT);
}
