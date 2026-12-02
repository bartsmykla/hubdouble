use http::StatusCode;
use hubdouble_testkit::fixture::ALICE_TOKEN;
use hubdouble_testkit::{GoGithub, TestServer};
use serde_json::json;

const HELLO_TREE: &str = "aaa96ced2d9a1c8e72c56b253a0e2fe78393feb7";

async fn server() -> TestServer {
    TestServer::builder()
        .fixture()
        .register(hubdouble_api_gitdata::register)
        .start()
        .await
}

#[tokio::test]
async fn a_commit_keeps_the_time_zone_of_each_given_date() {
    // Given a tree that holds hello.txt
    let s = server().await;
    let client = GoGithub::new(&s).with_token(ALICE_TOKEN);
    let tree = client
        .post(
            "repos/acme/public/git/trees",
            &json!({"tree": [{"path": "hello.txt", "mode": "100644", "type": "blob", "content": "hello\n"}]}),
        )
        .await;
    assert_eq!(tree.json()["sha"], HELLO_TREE);

    // When a commit names dates with offsets, as the docs example does
    let zoned = client
        .post(
            "repos/acme/public/git/commits",
            &json!({
                "message": "m",
                "tree": HELLO_TREE,
                "author": {"name": "Monalisa Octocat", "email": "octocat@github.com", "date": "2008-07-09T16:13:30+12:00"},
                "committer": {"name": "Hubot", "email": "hubot@github.com", "date": "2011-06-17T14:53:35-07:00"}
            }),
        )
        .await;
    let utc = client
        .post(
            "repos/acme/public/git/commits",
            &json!({
                "message": "m",
                "tree": HELLO_TREE,
                "author": {"name": "Monalisa Octocat", "email": "octocat@github.com", "date": "2008-07-09T04:13:30Z"},
                "committer": {"name": "Hubot", "email": "hubot@github.com", "date": "2011-06-17T21:53:35Z"}
            }),
        )
        .await;
    let bad_zone = client
        .post(
            "repos/acme/public/git/commits",
            &json!({
                "message": "m",
                "tree": HELLO_TREE,
                "author": {"name": "A", "email": "a@example.com", "date": "2008-07-09T16:13:30+1200"}
            }),
        )
        .await;

    // Then each commit has the bytes git writes for its dates, and both render the same UTC time
    assert_eq!(zoned.status, StatusCode::CREATED);
    let zoned = zoned.json();
    assert_eq!(zoned["sha"], "41e20b5c652d6f3cde56ebf452bec9cb3cc83c3f");
    assert_eq!(zoned["author"]["date"], "2008-07-09T04:13:30Z");
    assert_eq!(zoned["committer"]["date"], "2011-06-17T21:53:35Z");
    assert_eq!(utc.status, StatusCode::CREATED);
    assert_eq!(
        utc.json()["sha"],
        "164ab31cc56d4900bfa025cb0ffdfe894d5c1a7d"
    );
    assert_eq!(bad_zone.status, StatusCode::UNPROCESSABLE_ENTITY);
    let fetched = client
        .get("repos/acme/public/git/commits/41e20b5c652d6f3cde56ebf452bec9cb3cc83c3f")
        .await;
    assert_eq!(fetched.status, StatusCode::OK);
    assert_eq!(fetched.json()["author"]["date"], "2008-07-09T04:13:30Z");
}
