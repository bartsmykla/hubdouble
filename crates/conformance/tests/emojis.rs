use http::StatusCode;
use hubdouble_testkit::{Answer, GoGithub, TestServer};
use serde_json::Value;

async fn start() -> TestServer {
    TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .start()
        .await
}

fn ok(answer: &Answer, what: &str) -> Value {
    assert_eq!(answer.status, StatusCode::OK, "{what}: {:?}", answer.body);
    answer.json()
}

#[tokio::test]
async fn the_emojis_map_each_name_to_its_image() {
    // Given an anonymous client
    let server = start().await;
    let client = GoGithub::new(&server);

    // When it lists the emojis
    let emojis = ok(&client.get("emojis").await, "emojis");

    // Then the map holds what live GitHub listed on 2026-12-01, Unicode and GitHub's own
    assert_eq!(emojis.as_object().unwrap().len(), 1936);
    assert_eq!(
        emojis["+1"],
        "https://github.githubassets.com/images/icons/emoji/unicode/1f44d.png?v8"
    );
    assert_eq!(
        emojis["octocat"],
        "https://github.githubassets.com/images/icons/emoji/octocat.png?v8"
    );
}
