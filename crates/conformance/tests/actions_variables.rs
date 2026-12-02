#![expect(
    clippy::unwrap_used,
    reason = "tests fail immediately when an answer and its contract differ"
)]

use http::StatusCode;
use hubdouble_testkit::{GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const VARIABLES: &str = "repos/acme/public/actions/variables";

async fn start(extra: Vec<Value>) -> TestServer {
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for entry in fixture::seed().into_iter().chain(extra) {
        builder = builder.entry(entry);
    }
    builder.start().await
}

fn alice(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(fixture::ALICE_TOKEN)
}

fn names(list: &Value) -> Vec<&str> {
    list["variables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn variable_lists_page_by_ten_and_at_most_thirty() {
    // Given 31 variables of acme/public and of acme, for every repository
    let mut extra = Vec::new();
    for i in 0..31 {
        let name = format!("V{i:02}");
        extra.push(json!({"kind": "actions_variable", "repository": "acme/public", "name": name, "value": "x"}));
        extra.push(json!({"kind": "actions_variable", "organization": "acme", "name": name, "value": "x", "visibility": "all"}));
    }
    let server = start(extra).await;
    let client = alice(&server);

    for path in [
        VARIABLES.to_owned(),
        "repos/acme/public/actions/organization-variables".to_owned(),
    ] {
        // When each list is read without per_page, and with per_page above 30
        let first = client.get(&path).await;
        let most = client.get(&format!("{path}?per_page=100")).await;

        // Then the first holds 10 of 31 sorted by name, as live Kong/kong-mesh-gui did,
        // and the second the documented maximum of 30
        assert_eq!(first.status, StatusCode::OK);
        let body = first.json();
        assert_eq!(body["total_count"], 31);
        assert_eq!(
            names(&body),
            (0..10).map(|i| format!("V{i:02}")).collect::<Vec<_>>()
        );
        assert!(
            first.header("link").contains("page=4>; rel=\"last\""),
            "{path}"
        );
        let body = most.json();
        assert_eq!(body["variables"].as_array().unwrap().len(), 30);
        assert!(
            most.header("link").contains("page=2>; rel=\"last\""),
            "{path}"
        );
    }
}
