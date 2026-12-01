use http::{HeaderMap, HeaderValue, Method, StatusCode};
use hubdouble_testkit::{Answer, GoGithub, TestServer};
use serde_json::{Value, json};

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

fn text(answer: &Answer) -> &str {
    std::str::from_utf8(&answer.body).unwrap_or_else(|e| panic!("the body is not text: {e}"))
}

#[tokio::test]
async fn the_root_links_to_the_api_on_the_base_the_request_came_in_on() {
    // Given an anonymous client on the plain base and one on the enterprise base
    let server = start().await;
    let plain = GoGithub::new(&server);
    let enterprise = GoGithub::enterprise(&server);

    // When each reads the API root
    let root = ok(&plain.get("").await, "root");
    let prefixed = ok(&enterprise.get("").await, "enterprise root");

    // Then the links are GitHub's templates on that base, and the first of them answers
    let base = plain.base().trim_end_matches('/');
    assert_eq!(root["rate_limit_url"], format!("{base}/rate_limit"));
    assert_eq!(
        root["repository_url"],
        format!("{base}/repos/{{owner}}/{{repo}}")
    );
    assert_eq!(
        root["issue_search_url"],
        format!("{base}/search/issues?q={{query}}{{&page,per_page,sort,order}}")
    );
    assert_eq!(
        root["following_url"],
        format!("{base}/user/following{{/target}}")
    );
    assert_eq!(root.as_object().unwrap().len(), 33);
    assert_eq!(prefixed["emojis_url"], format!("{base}/api/v3/emojis"));
    let html = root["current_user_authorizations_html_url"]
        .as_str()
        .unwrap();
    assert!(html.ends_with("/settings/connections/applications{/client_id}"));
    let emojis = root["emojis_url"].as_str().unwrap();
    let path = emojis.strip_prefix(plain.base()).unwrap();
    assert_eq!(plain.get(path).await.status, StatusCode::OK);
}

#[tokio::test]
async fn the_root_of_the_newer_api_version_has_no_authorizations_or_hub_link() {
    // Given an anonymous client that asks for API version 2026-03-10
    let server = start().await;
    let client = GoGithub::new(&server);
    let mut newer = HeaderMap::new();
    newer.insert(
        "x-github-api-version",
        HeaderValue::from_static("2026-03-10"),
    );

    // When it reads the API root with the default version and with the newer one
    let older = ok(&client.get("").await, "root");
    let root = ok(
        &client.call_headers(Method::GET, "", newer).await,
        "root of the newer version",
    );

    // Then the newer root lacks the two links that the version removes, and only those
    let mut expected = older.clone();
    for removed in ["authorizations_url", "hub_url"] {
        assert!(older[removed].is_string(), "{removed}");
        expected.as_object_mut().unwrap().remove(removed);
    }
    assert_eq!(root.as_object().unwrap().len(), 31);
    assert_eq!(root, expected);
}

#[tokio::test]
async fn the_versions_list_is_the_set_that_the_version_header_accepts() {
    // Given an anonymous client
    let server = start().await;
    let client = GoGithub::new(&server);
    let with_version = |version: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-github-api-version",
            HeaderValue::from_str(version).unwrap(),
        );
        headers
    };

    // When it lists the API versions and sends each one, and one that is not listed
    let listed = ok(&client.get("versions").await, "versions");
    let mut selected = Vec::new();
    for version in listed.as_array().unwrap() {
        let version = version.as_str().unwrap();
        let answer = client
            .call_headers(Method::GET, "versions", with_version(version))
            .await;
        assert_eq!(answer.status, StatusCode::OK, "{version}");
        selected.push(answer.header("x-github-api-version-selected").to_owned());
    }
    let unlisted = client
        .call_headers(Method::GET, "versions", with_version("2021-01-01"))
        .await;

    // Then the list is GitHub's, newest first, the server selects each, and refuses the other
    assert_eq!(listed, json!(["2026-03-10", "2022-11-28"]));
    assert_eq!(selected, ["2026-03-10", "2022-11-28"]);
    assert_eq!(unlisted.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_zen_is_plain_text_and_the_octocat_says_it_or_the_words_it_is_given() {
    // Given an anonymous client and a clock that stands still
    let server = start().await;
    let client = GoGithub::new(&server);

    // When it reads the zen, the octocat, and the octocat with words
    let zen = client.get("zen").await;
    let octocat = client.get("octocat").await;
    let hello = client.get("octocat?s=Hello%20there").await;

    // Then the zen is one line of plain text, and each octocat is a stream with a bubble
    assert_eq!(zen.status, StatusCode::OK);
    assert_eq!(zen.header("content-type"), "text/plain;charset=utf-8");
    let saying = text(&zen);
    assert!(!saying.is_empty() && !saying.contains('\n'));
    assert_eq!(octocat.status, StatusCode::OK);
    assert_eq!(octocat.header("content-type"), "application/octocat-stream");
    assert!(text(&octocat).contains(&format!("| {saying} |")));
    assert_eq!(hello.header("content-type"), "application/octocat-stream");
    assert!(text(&hello).contains("   | Hello there |\n"));
    assert!(text(&hello).contains("   |_   _________|\n"));
}
