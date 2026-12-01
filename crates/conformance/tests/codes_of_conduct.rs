use http::{HeaderMap, Method, StatusCode};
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
async fn an_unchanged_list_or_code_of_conduct_is_not_modified() {
    // Given an anonymous client and its first read of the list and of one code of conduct
    let server = start().await;
    let client = GoGithub::new(&server);
    let paths = ["codes_of_conduct", "codes_of_conduct/django"];
    let mut tags = Vec::new();
    for path in paths {
        let first = client.get(path).await;
        assert_eq!(first.status, StatusCode::OK, "{path}");
        tags.push(first.headers["etag"].clone());
    }

    // When it reads each again with the tag of its first answer
    let mut again = Vec::new();
    for (path, tag) in paths.into_iter().zip(tags) {
        let mut tagged = HeaderMap::new();
        tagged.insert("if-none-match", tag);
        again.push(client.call_headers(Method::GET, path, tagged).await);
    }

    // Then neither is modified
    for answer in again {
        assert_eq!(answer.status, StatusCode::NOT_MODIFIED);
        assert!(answer.body.is_empty());
    }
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
    let django = ok(&client.get("codes_of_conduct/django").await, "django");
    let unknown = client.get("codes_of_conduct/nope").await;
    let other_case = client.get("codes_of_conduct/Django").await;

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
    let citizen_body = citizen["body"].as_str().unwrap();
    assert_eq!(citizen_body.len(), 6733);
    assert!(citizen_body.contains(
        "under a [Creative Commons Attribution-ShareAlike license](http://creativecommons.org/licenses/by-sa/3.0/)"
    ));
    assert!(body.contains(
        "version 2.0, available at\nhttps://www.contributor-covenant.org/version/2/0/code_of_conduct.html."
    ));
    assert_eq!(django["name"], "Django");
    assert_eq!(django["url"], listed[0]["url"]);
    let django_body = django["body"].as_str().unwrap();
    assert!(django_body.starts_with("# [COMMUNITY_NAME] Code of Conduct\n\nLike the technical"));
    assert_eq!(django_body.len(), 4450);
    assert!(django_body.contains(
        "Original text courtesy of the [Speak Up! project](http://web.archive.org/web/20141109123859/http://speakup.io/coc.html)."
    ));
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert_eq!(other_case.status, StatusCode::NOT_FOUND);
    assert_eq!(
        unknown.json()["documentation_url"],
        "https://docs.github.com/rest/codes-of-conduct/codes-of-conduct#get-a-code-of-conduct"
    );
}
