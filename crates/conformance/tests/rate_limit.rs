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

    // When it reads the rate limit with each API version
    let answer = client.get("rate_limit").await;
    let body = ok(&answer, "rate limit");
    let mut newer = HeaderMap::new();
    newer.insert(
        "x-github-api-version",
        HeaderValue::from_static("2026-03-10"),
    );
    let newer = ok(
        &client.call_headers(Method::GET, "rate_limit", newer).await,
        "rate limit of the newer version",
    );

    // Then each resource has the counters of that resource's answers, the unused ones are whole,
    // and the newer version keeps `rate`, as live GitHub does for an anonymous caller
    assert_eq!(newer, body);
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
    assert_eq!(
        resources["search"],
        json!({"limit": 10, "remaining": 9, "reset": now + MINUTE, "used": 1})
    );
    assert_eq!(resources["graphql"], counters(&graphql));
    assert_eq!(
        resources["graphql"],
        json!({"limit": 0, "remaining": 0, "reset": now + HOUR, "used": 0})
    );
    assert_eq!(
        resources["integration_manifest"],
        json!({"limit": 5000, "remaining": 5000, "reset": now + HOUR, "used": 0})
    );
    assert_eq!(answer.header("x-ratelimit-resource"), "core");
}

#[tokio::test]
async fn the_rate_limit_is_not_cached_and_answers_a_conditional_read() {
    // Given a user's client and its first read of the rate limit
    let server = start().await;
    let alice = GoGithub::new(&server).with_token(fixture::ALICE_TOKEN);
    let first = alice.get("rate_limit").await;
    assert_eq!(first.status, StatusCode::OK);

    // When it reads again with the tag of the first answer
    let mut tagged = HeaderMap::new();
    tagged.insert("if-none-match", first.headers["etag"].clone());
    let again = alice.call_headers(Method::GET, "rate_limit", tagged).await;

    // Then a cache must ask again before it reuses the answer, as live GitHub says, and the
    // unchanged answer is not modified
    assert_eq!(first.header("cache-control"), "no-cache");
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);
    assert!(again.body.is_empty());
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

    // Then the counters are those of a signed-in caller's answers, with the resources and limits of
    // a live signed-in read, and the newer version has no `rate`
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
    assert_eq!(
        resources["search"],
        json!({"limit": 30, "remaining": 29, "reset": now + MINUTE, "used": 1})
    );
    assert_eq!(resources["graphql"], counters(&graphql));
    assert_eq!(
        resources["graphql"],
        json!({"limit": 5000, "remaining": 4999, "reset": now + HOUR, "used": 1})
    );
    assert_eq!(
        resources["code_search"],
        json!({"limit": 10, "remaining": 10, "reset": now + MINUTE, "used": 0})
    );
    let unused = |limit: i64, window: i64| json!({"limit": limit, "remaining": limit, "reset": now + window, "used": 0});
    let mut live = json!({
        "core": resources["core"],
        "search": resources["search"],
        "graphql": resources["graphql"],
        "integration_manifest": unused(5000, HOUR),
        "source_import": unused(100, MINUTE),
        "code_scanning_autofix": unused(10, MINUTE),
        "actions_runner_registration": unused(10_000, HOUR),
        "scim": unused(15_000, HOUR),
        "dependency_snapshots": unused(100, MINUTE),
        "dependency_sbom": unused(100, MINUTE),
        "audit_log": unused(1750, HOUR),
        "audit_log_streaming": unused(15, HOUR),
        "code_search": unused(10, MINUTE),
        "copilot_usage_records": unused(1750, HOUR),
        "enterprise_token_inventory": unused(1750, HOUR),
    });
    assert_eq!(*resources, live);
    assert_eq!(names(&body), ["rate", "resources"]);
    assert_eq!(newer, json!({"resources": live.take()}));
}
