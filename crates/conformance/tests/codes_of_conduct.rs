use http::StatusCode;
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

#[tokio::test]
async fn the_codes_of_conduct_list_two_and_serve_a_third_by_key() {
    // Given an anonymous client
    let server = start().await;
    let client = GoGithub::new(&server);
    let base = client.base().to_owned();

    // When it lists the codes of conduct, reads a listed one, an unlisted one and an unknown one
    let listed = ok(&client.get("codes_of_conduct").await, "list");
    let covenant = ok(
        &client.get("codes_of_conduct/contributor_covenant").await,
        "contributor covenant",
    );
    let citizen = ok(
        &client.get("codes_of_conduct/citizen_code_of_conduct").await,
        "citizen code of conduct",
    );
    let unknown = client.get("codes_of_conduct/nope").await;

    // Then the list is GitHub's two without bodies, a read adds the body, and an unknown key is a 404
    assert_eq!(
        listed,
        json!([
            {
                "key": "django",
                "name": "Django",
                "html_url": null,
                "url": format!("{base}codes_of_conduct/django"),
            },
            {
                "key": "contributor_covenant",
                "name": "Contributor Covenant",
                "html_url": null,
                "url": format!("{base}codes_of_conduct/contributor_covenant"),
            },
        ])
    );
    assert_eq!(covenant["key"], "contributor_covenant");
    assert_eq!(covenant["html_url"], Value::Null);
    assert_eq!(covenant["url"], listed[1]["url"]);
    let body = covenant["body"].as_str().unwrap();
    assert!(body.starts_with("# Contributor Covenant Code of Conduct\n\n## Our Pledge\n"));
    assert_eq!(body.len(), 5224);
    assert_eq!(citizen["name"], "Citizen Code Of Conduct");
    assert!(
        citizen["body"]
            .as_str()
            .unwrap()
            .starts_with("# Citizen Code of Conduct\n")
    );
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert_eq!(
        unknown.json()["documentation_url"],
        "https://docs.github.com/rest/codes-of-conduct/codes-of-conduct#get-a-code-of-conduct"
    );
}
