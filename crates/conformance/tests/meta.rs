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

const LIVE_SAYINGS: [&str; 15] = [
    "Accessible for all.",
    "Anything added dilutes everything else.",
    "Approachable is better than simple.",
    "Avoid administrative distraction.",
    "Design for failure.",
    "Encourage flow.",
    "Favor focus over features.",
    "Half measures are as bad as nothing at all.",
    "It's not fully shipped until it's fast.",
    "Keep it logically awesome.",
    "Mind your words, they are important.",
    "Non-blocking is better than blocking.",
    "Practicality beats purity.",
    "Responsive is better than fast.",
    "Speak like a human.",
];

const LIVE_ROOT: &str = r#"{"current_user_url":"https://api.github.com/user","current_user_authorizations_html_url":"https://github.com/settings/connections/applications{/client_id}","authorizations_url":"https://api.github.com/authorizations","code_search_url":"https://api.github.com/search/code?q={query}{&page,per_page,sort,order}","commit_search_url":"https://api.github.com/search/commits?q={query}{&page,per_page,sort,order}","emails_url":"https://api.github.com/user/emails","emojis_url":"https://api.github.com/emojis","events_url":"https://api.github.com/events","feeds_url":"https://api.github.com/feeds","followers_url":"https://api.github.com/user/followers","following_url":"https://api.github.com/user/following{/target}","gists_url":"https://api.github.com/gists{/gist_id}","hub_url":"https://api.github.com/hub","issue_search_url":"https://api.github.com/search/issues?q={query}{&page,per_page,sort,order}","issues_url":"https://api.github.com/issues","keys_url":"https://api.github.com/user/keys","label_search_url":"https://api.github.com/search/labels?q={query}&repository_id={repository_id}{&page,per_page}","notifications_url":"https://api.github.com/notifications","organization_url":"https://api.github.com/orgs/{org}","organization_repositories_url":"https://api.github.com/orgs/{org}/repos{?type,page,per_page,sort}","organization_teams_url":"https://api.github.com/orgs/{org}/teams","public_gists_url":"https://api.github.com/gists/public","rate_limit_url":"https://api.github.com/rate_limit","repository_url":"https://api.github.com/repos/{owner}/{repo}","repository_search_url":"https://api.github.com/search/repositories?q={query}{&page,per_page,sort,order}","current_user_repositories_url":"https://api.github.com/user/repos{?type,page,per_page,sort}","starred_url":"https://api.github.com/user/starred{/owner}{/repo}","starred_gists_url":"https://api.github.com/gists/starred","topic_search_url":"https://api.github.com/search/topics?q={query}{&page,per_page}","user_url":"https://api.github.com/users/{user}","user_organizations_url":"https://api.github.com/user/orgs","user_repositories_url":"https://api.github.com/users/{user}/repos{?type,page,per_page,sort}","user_search_url":"https://api.github.com/search/users?q={query}{&page,per_page,sort,order}"}"#;

fn live_root_on(api: &str, web: &str) -> Value {
    let moved = LIVE_ROOT
        .replace("https://api.github.com", api)
        .replace("https://github.com", web);
    serde_json::from_str(&moved).unwrap_or_else(|e| panic!("the live root is not JSON: {e}"))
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
    assert_eq!(root, live_root_on(base, base));
    assert_eq!(root.as_object().unwrap().len(), 33);
    assert_eq!(prefixed, live_root_on(&format!("{base}/api/v3"), base));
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

    // When it reads the API root with the newer version
    let root = ok(
        &client.call_headers(Method::GET, "", newer).await,
        "root of the newer version",
    );

    // Then it is the live root of that version on this base: the 33 links without the two that
    // the version removes
    let base = client.base().trim_end_matches('/');
    let mut expected = live_root_on(base, base);
    for removed in ["authorizations_url", "hub_url"] {
        let link = expected.as_object_mut().unwrap().remove(removed);
        assert!(link.is_some(), "{removed}");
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

    // Then the zen is one of the sayings of live GitHub as plain text, and each octocat is a
    // stream with a bubble
    assert_eq!(zen.status, StatusCode::OK);
    assert_eq!(zen.header("content-type"), "text/plain;charset=utf-8");
    let saying = text(&zen);
    assert!(LIVE_SAYINGS.contains(&saying), "{saying}");
    assert_eq!(octocat.status, StatusCode::OK);
    assert_eq!(octocat.header("content-type"), "application/octocat-stream");
    assert!(text(&octocat).contains(&format!("| {saying} |")));
    assert_eq!(hello.header("content-type"), "application/octocat-stream");
    assert!(text(&hello).contains("   | Hello there |\n"));
    assert!(text(&hello).contains("   |_   _________|\n"));
}

#[tokio::test]
async fn the_octocat_says_only_plain_words_and_a_saying_for_anything_else() {
    // Given an anonymous client, the saying of the paused clock, and words as live GitHub took
    // or refused them on 2026-12-01
    let server = start().await;
    let client = GoGithub::new(&server);
    let zen = client.get("zen").await;
    let saying = text(&zen).to_owned();
    assert!(LIVE_SAYINGS.contains(&saying.as_str()), "{saying}");
    let spoken = [
        ("a-b", "a-b"),
        ("a_b", "a_b"),
        ("a%2Cb", "a,b"),
        ("a%2Fb", "a/b"),
        ("a1", "a1"),
        ("%20%20a%20", "  a "),
    ];
    let refused = [
        "one%0Atwo",
        "%F0%9F%98%80",
        "caf%C3%A9",
        "a%09b",
        "a%7Cb",
        "a.",
        "a%27b",
        "a%3F",
        "a%2Bb",
        "%20",
        "",
    ];

    // When the octocat is asked to say each of them
    let mut bubbles = Vec::new();
    for (sent, words) in spoken {
        let answer = client.get(&format!("octocat?s={sent}")).await;
        bubbles.push((sent, words.to_owned(), answer));
    }
    for sent in refused {
        let answer = client.get(&format!("octocat?s={sent}")).await;
        bubbles.push((sent, saying.clone(), answer));
    }

    // Then it says the plain words as they are, and the saying in place of the others
    for (sent, words, answer) in bubbles {
        assert_eq!(answer.status, StatusCode::OK, "{sent}");
        assert!(
            text(&answer).contains(&format!("   | {words} |\n")),
            "{sent}: {}",
            text(&answer)
        );
    }
}
