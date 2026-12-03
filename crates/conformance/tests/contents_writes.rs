use http::StatusCode;
use hubdouble_testkit::fixture::ALICE_TOKEN;
use hubdouble_testkit::{GoGithub, TestServer, contents_path};
use serde_json::json;

#[tokio::test]
async fn the_links_of_a_file_escape_its_path_as_github_writes_them() {
    // Given files whose names hold a plus sign and spaces
    let s = TestServer::builder()
        .register(hubdouble_api_gitdata::register)
        .fixture()
        .entry(
            json!({"kind": "repository", "owner": "acme", "name": "escapes",
                      "visibility": "public",
                      "files": {"C++.gitignore": "*.o\n", "with space/a b.txt": "x\n"}}),
        )
        .start()
        .await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);

    // When each file is read
    let plus = client
        .get(&format!(
            "repos/acme/escapes/contents/{}",
            contents_path("C++.gitignore")
        ))
        .await;
    let space = client
        .get(&format!(
            "repos/acme/escapes/contents/{}",
            contents_path("with space/a b.txt")
        ))
        .await;

    // Then the API and web links escape the path per segment and the download link keeps a plus sign,
    // as live github/gitignore C++.gitignore and microsoft/TypeScript paths with spaces answered on 2026-12-03
    assert_eq!(plus.status, StatusCode::OK);
    let plus = plus.json();
    let api = plus["url"].as_str().unwrap();
    assert!(
        api.ends_with("/repos/acme/escapes/contents/C%2B%2B.gitignore?ref=main"),
        "{api}"
    );
    assert_eq!(plus["_links"]["self"], plus["url"]);
    let html = plus["html_url"].as_str().unwrap();
    assert!(
        html.ends_with("/acme/escapes/blob/main/C%2B%2B.gitignore"),
        "{html}"
    );
    assert_eq!(plus["_links"]["html"], plus["html_url"]);
    let download = plus["download_url"].as_str().unwrap();
    assert!(download.ends_with("/main/C++.gitignore"), "{download}");
    assert_eq!(plus["path"], "C++.gitignore");

    assert_eq!(space.status, StatusCode::OK);
    let space = space.json();
    let api = space["url"].as_str().unwrap();
    assert!(
        api.ends_with("/contents/with%20space/a%20b.txt?ref=main"),
        "{api}"
    );
    let html = space["html_url"].as_str().unwrap();
    assert!(
        html.ends_with("/blob/main/with%20space/a%20b.txt"),
        "{html}"
    );
    let download = space["download_url"].as_str().unwrap();
    assert!(
        download.ends_with("/main/with%20space/a%20b.txt"),
        "{download}"
    );
}
