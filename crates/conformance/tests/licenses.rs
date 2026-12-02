use http::StatusCode;
use hubdouble_testkit::{Answer, GoGithub, TestServer};
use serde_json::{Value, json};

const LISTED: [&str; 13] = [
    "agpl-3.0",
    "apache-2.0",
    "bsd-2-clause",
    "bsd-3-clause",
    "bsl-1.0",
    "cc0-1.0",
    "epl-2.0",
    "gpl-2.0",
    "gpl-3.0",
    "lgpl-2.1",
    "mit",
    "mpl-2.0",
    "unlicense",
];
const FEATURED: [&str; 3] = ["apache-2.0", "gpl-3.0", "mit"];
const DOCS: &str = "https://docs.github.com/rest/licenses/licenses#get-a-license";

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

fn keys(list: &Value) -> Vec<&str> {
    list.as_array()
        .into_iter()
        .flatten()
        .map(|license| license["key"].as_str().unwrap_or("a license without a key"))
        .collect()
}

#[tokio::test]
async fn the_list_holds_the_commonly_used_licenses_in_key_order() {
    // Given an anonymous client
    let server = start().await;
    let client = GoGithub::new(&server);
    let base = client.base().to_owned();

    // When it lists the licenses
    let listed = ok(&client.get("licenses").await, "list");

    // Then the list is the 13 that live GitHub listed on 2026-12-01, each in its short form
    assert_eq!(keys(&listed), LISTED);
    assert_eq!(
        listed[10],
        json!({
            "key": "mit",
            "name": "MIT License",
            "spdx_id": "MIT",
            "url": format!("{base}licenses/mit"),
            "node_id": "MDc6TGljZW5zZTEz",
        })
    );
    assert_eq!(listed[0]["name"], "GNU Affero General Public License v3.0");
    assert_eq!(listed[0]["node_id"], "MDc6TGljZW5zZTE=");
}

#[tokio::test]
async fn the_featured_parameter_reads_as_a_rails_boolean() {
    // Given an anonymous client
    let server = start().await;
    let client = GoGithub::new(&server);
    let not_featured: Vec<&str> = LISTED
        .into_iter()
        .filter(|key| !FEATURED.contains(key))
        .collect();

    // When it lists the licenses with each value that a live read of 2026-12-01 took
    let mut answers = Vec::new();
    for value in [
        "true", "1", "TRUE", "bogus", "False", "no", "null", "false", "FALSE", "0", "f", "off", "",
    ] {
        let list = ok(
            &client.get(&format!("licenses?featured={value}")).await,
            value,
        );
        answers.push((value, list));
    }

    // Then an empty value lists all, a false value of Rails the ones that are not featured, and
    // every other value the featured ones
    for (value, list) in &answers {
        let listed = keys(list);
        match *value {
            "" => assert_eq!(listed, LISTED, "{value}"),
            "false" | "FALSE" | "0" | "f" | "off" => assert_eq!(listed, not_featured, "{value}"),
            _ => assert_eq!(listed, FEATURED, "{value}"),
        }
    }
}

#[tokio::test]
async fn the_list_has_pages() {
    // Given an anonymous client
    let server = start().await;
    let client = GoGithub::new(&server);

    // When it reads the second page of two, and a page past the last
    let second = client.get("licenses?per_page=2&page=2").await;
    let past = client.get("licenses?per_page=5&page=9").await;

    // Then the page holds the third and fourth license and links to the seventh page as the
    // last, as live `gh api -i 'licenses?per_page=2&page=2'` did, and a page past the last is
    // empty
    assert_eq!(
        keys(&ok(&second, "second page")),
        ["bsd-2-clause", "bsd-3-clause"]
    );
    let link = second.header("link");
    assert!(
        link.contains("licenses?per_page=2&page=3>; rel=\"next\""),
        "{link}"
    );
    assert!(
        link.contains("licenses?per_page=2&page=7>; rel=\"last\""),
        "{link}"
    );
    assert_eq!(ok(&past, "past the last page"), json!([]));
}

#[tokio::test]
async fn a_license_is_read_by_its_key_in_any_case() {
    // Given an anonymous client
    let server = start().await;
    let client = GoGithub::new(&server);
    let base = client.base().to_owned();

    // When it reads a license by its key and by its key in upper case
    let mit = ok(&client.get("licenses/mit").await, "mit");
    let upper = ok(&client.get("licenses/MIT").await, "MIT");

    // Then both are the license that live `gh api licenses/mit` answered on 2026-12-01
    assert_eq!(mit, upper);
    let body = mit["body"].as_str().unwrap();
    assert!(
        body.starts_with(
            "MIT License\n\nCopyright (c) [year] [fullname]\n\nPermission is hereby granted"
        ),
        "{body}"
    );
    assert_eq!(body.len(), 1069);
    let mut without_body = mit.clone();
    without_body.as_object_mut().unwrap().remove("body");
    assert_eq!(
        without_body,
        json!({
            "key": "mit",
            "name": "MIT License",
            "spdx_id": "MIT",
            "url": format!("{base}licenses/mit"),
            "node_id": "MDc6TGljZW5zZTEz",
            "html_url": "http://choosealicense.com/licenses/mit/",
            "description": "A short and simple permissive license with conditions only requiring preservation of copyright and license notices. Licensed works, modifications, and larger works may be distributed under different terms and without source code.",
            "implementation": "Create a text file (typically named LICENSE or LICENSE.txt) in the root of your source code and copy the text of the license into the file. Replace [year] with the current year and [fullname] with the name (or names) of the copyright holders.",
            "permissions": ["commercial-use", "modifications", "distribution", "private-use"],
            "conditions": ["include-copyright"],
            "limitations": ["liability", "warranty"],
            "featured": true,
        })
    );
}

#[tokio::test]
async fn a_license_outside_the_list_is_read_and_an_unknown_key_is_not_found() {
    // Given an anonymous client
    let server = start().await;
    let client = GoGithub::new(&server);

    // When it reads two licenses that the list leaves out, and two keys that are no license
    let wtfpl = ok(&client.get("licenses/wtfpl").await, "wtfpl");
    let blue_oak = ok(&client.get("licenses/blueoak-1.0.0").await, "blueoak-1.0.0");
    let unknown = client.get("licenses/nope").await;
    let other = client.get("licenses/other").await;

    // Then the two are served as live GitHub served them on 2026-12-01, one with a node ID of
    // the newer form, and the others are GitHub's 404
    assert_eq!(wtfpl["spdx_id"], "WTFPL");
    assert_eq!(wtfpl["featured"], false);
    assert_eq!(wtfpl["conditions"], json!([]));
    assert_eq!(wtfpl["node_id"], "MDc6TGljZW5zZTE4");
    assert_eq!(blue_oak["spdx_id"], "BlueOak-1.0.0");
    assert_eq!(blue_oak["node_id"], "L_kgCtYmx1ZW9hay0xLjAuMA");
    for answer in [unknown, other] {
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
        assert_eq!(answer.json()["documentation_url"], DOCS);
    }
}
