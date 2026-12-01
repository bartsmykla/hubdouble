use http::{HeaderMap, HeaderValue, Method, StatusCode};
use hubdouble_model::Timestamp;
use hubdouble_testkit::{Answer, GoGithub, Graphql, TestServer, fixture};
use serde_json::{Value, json};

const HOUR: i64 = 3600;
const MINUTE: i64 = 60;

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

fn counters(answer: &Answer) -> Value {
    let number = |name| {
        answer
            .header(name)
            .parse::<i64>()
            .unwrap_or_else(|e| panic!("{name} is not a number: {e}"))
    };
    json!({
        "limit": number("x-ratelimit-limit"),
        "remaining": number("x-ratelimit-remaining"),
        "reset": number("x-ratelimit-reset"),
        "used": number("x-ratelimit-used"),
    })
}

fn names(object: &Value) -> Vec<&str> {
    object
        .as_object()
        .unwrap_or_else(|| panic!("{object} is not an object"))
        .keys()
        .map(String::as_str)
        .collect()
}

#[tokio::test]
async fn an_anonymous_rate_limit_reports_the_counters_of_the_answers() {
    // Given an anonymous client, and the headers of its core, search and GraphQL answers
    let server = start().await;
    let client = GoGithub::new(&server);
    let core = client.get("zen").await;
    let search = client
        .get("search/issues?q=repo:acme/public+is:issue")
        .await;
    assert_eq!(search.status, StatusCode::OK);
    let graphql = Graphql::new(GoGithub::new(&server))
        .query("{ viewer { login } }", &json!({}))
        .await;
    assert_eq!(graphql.status, StatusCode::FORBIDDEN);

    // When it reads the rate limit
    let answer = client.get("rate_limit").await;
    let body = ok(&answer, "rate limit");

    // Then each resource has the counters of that resource's answers, and the unused ones are whole
    let now = Timestamp::SEED.unix();
    let resources = &body["resources"];
    assert_eq!(
        names(resources),
        [
            "code_search",
            "core",
            "graphql",
            "integration_manifest",
            "search"
        ]
    );
    assert_eq!(
        resources["core"],
        json!({"limit": 60, "remaining": 59, "reset": now + HOUR, "used": 1})
    );
    assert_eq!(resources["core"], counters(&core));
    assert_eq!(resources["core"], counters(&answer));
    assert_eq!(body["rate"], resources["core"]);
    assert_eq!(resources["code_search"], resources["core"]);
    assert_eq!(resources["search"], counters(&search));
    assert_eq!(resources["search"]["limit"], 10);
    assert_eq!(resources["search"]["reset"], now + MINUTE);
    assert_eq!(resources["graphql"], counters(&graphql));
    assert_eq!(resources["graphql"]["limit"], 0);
    assert_eq!(
        resources["integration_manifest"],
        json!({"limit": 5000, "remaining": 5000, "reset": now + HOUR, "used": 0})
    );
    assert_eq!(answer.header("x-ratelimit-resource"), "core");
}

#[tokio::test]
async fn a_signed_in_rate_limit_reports_the_higher_counters_of_the_answers() {
    // Given a user's client, a later clock, and the headers of its core, search and GraphQL answers
    let server = start().await;
    server.clock.advance(HOUR);
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let core = alice.get("user").await;
    let search = alice.get("search/issues?q=repo:acme/public+is:issue").await;
    assert_eq!(search.status, StatusCode::OK);
    let graphql = Graphql::new(GoGithub::new(&server).with_token(fixture::ALICE_TOKEN))
        .query("{ viewer { login } }", &json!({}))
        .await;
    assert_eq!(graphql.status, StatusCode::OK);

    // When it reads the rate limit with each API version
    let answer = alice.get("rate_limit").await;
    let body = ok(&answer, "rate limit");
    let mut newer = HeaderMap::new();
    newer.insert(
        "x-github-api-version",
        HeaderValue::from_static("2026-03-10"),
    );
    let newer = ok(
        &alice.call_headers(Method::GET, "rate_limit", newer).await,
        "rate limit of the newer version",
    );

    // Then the counters are those of a signed-in caller's answers, with GitHub's documented resources
    let now = Timestamp::SEED.unix() + HOUR;
    let resources = &body["resources"];
    assert_eq!(
        resources["core"],
        json!({"limit": 5000, "remaining": 4999, "reset": now + HOUR, "used": 1})
    );
    assert_eq!(resources["core"], counters(&core));
    assert_eq!(resources["core"], counters(&answer));
    assert_eq!(body["rate"], resources["core"]);
    assert_eq!(resources["search"], counters(&search));
    assert_eq!(resources["search"]["limit"], 30);
    assert_eq!(resources["graphql"], counters(&graphql));
    assert_eq!(resources["graphql"]["limit"], 5000);
    assert_eq!(
        resources["code_search"],
        json!({"limit": 10, "remaining": 10, "reset": now + MINUTE, "used": 0})
    );
    assert_eq!(
        names(resources),
        [
            "actions_runner_registration",
            "code_scanning_autofix",
            "code_search",
            "core",
            "dependency_snapshots",
            "graphql",
            "integration_manifest",
            "scim",
            "search",
            "source_import"
        ]
    );
    assert_eq!(newer, body);
}
