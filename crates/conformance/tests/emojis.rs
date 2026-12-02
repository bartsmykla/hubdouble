use http::{HeaderMap, Method, StatusCode};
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

    // When it lists the emojis, and again with the tag of the first answer
    let first = client.get("emojis").await;
    let emojis = ok(&first, "emojis");
    let mut tagged = HeaderMap::new();
    tagged.insert("if-none-match", first.headers["etag"].clone());
    let again = client.call_headers(Method::GET, "emojis", tagged).await;

    // Then the map holds what live GitHub listed on 2026-12-01, Unicode and GitHub's own, and the
    // second read is not modified
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);
    assert!(again.body.is_empty());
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
