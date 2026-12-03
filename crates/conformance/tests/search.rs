use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use hubdouble_admin::Registrar;
use hubdouble_model::{
    Access, ApiError, Enforcement, Issue, IssueComment, IssueState, Label, Pull, PullRef, Repo,
    Review, ReviewComment, ReviewState, Rule, Ruleset, RulesetSource, RulesetTarget, Side,
    StateReason, Status, StatusState, SubjectType, Timestamp, Token, TokenKind, node_id,
};
use hubdouble_store::{
    IssueComments, Issues, Labels, Repos, ReviewComments, Reviews, Rulesets, Statuses, Tokens,
    TxMut,
};
use hubdouble_testkit::{Answer, GoGithub, Graphql, TestServer, fixture};
use serde_json::{Value, json};

const DAVE_TOKEN: &str = "ghp_da4e0000000000000000000000000000000";
const INSTALLATION_TOKEN: &str = "ghs_search_conformance";
const APP_USER_TOKEN: &str = "ghu_search_conformance";
const REVIEW_COMMENT_ID: i64 = 9_001;

const SEARCH: &str = "query($query: String!, $first: Int!, $after: String) {
  search(query: $query, type: ISSUE, first: $first, after: $after) {
    issueCount
    pageInfo { hasNextPage endCursor }
    nodes { __typename ... on PullRequest { title } ... on Issue { title } }
  }
}";

struct Item {
    repo: i64,
    number: i64,
    title: &'static str,
    body: &'static str,
    author: i64,
    closed: bool,
    labels: &'static [&'static str],
    branches: Option<(&'static str, &'static str)>,
    draft: bool,
    merged: bool,
}

const PUBLIC: i64 = fixture::PUBLIC_REPO_ID;
const PRIVATE: i64 = fixture::PRIVATE_REPO_ID;
const NOTES: i64 = 3003;
const ERIN_ID: i64 = 1005;

const ITEMS: &[Item] = &[
    Item {
        repo: PUBLIC,
        number: 1,
        title: "Proposal alpha",
        body: "",
        author: fixture::BOB_ID,
        closed: false,
        labels: &[],
        branches: Some(("prompts/proposal-alpha", "main")),
        draft: false,
        merged: false,
    },
    Item {
        repo: PUBLIC,
        number: 2,
        title: "Proposal beta",
        body: "",
        author: fixture::ALICE_ID,
        closed: false,
        labels: &[],
        branches: Some(("prompts/proposal-beta", "main")),
        draft: true,
        merged: false,
    },
    Item {
        repo: PUBLIC,
        number: 3,
        title: "Fix the parser",
        body: "",
        author: fixture::BOB_ID,
        closed: true,
        labels: &["bug"],
        branches: Some(("fix-parser", "develop")),
        draft: false,
        merged: true,
    },
    Item {
        repo: PUBLIC,
        number: 4,
        title: "Parser crashes",
        body: "It fails on quotes",
        author: fixture::CAROL_ID,
        closed: false,
        labels: &["Bug", "good first issue"],
        branches: None,
        draft: false,
        merged: false,
    },
    Item {
        repo: PUBLIC,
        number: 5,
        title: "Write docs",
        body: "Explain the PARSER",
        author: fixture::ALICE_ID,
        closed: true,
        labels: &["docs"],
        branches: None,
        draft: false,
        merged: false,
    },
    Item {
        repo: PUBLIC,
        number: 6,
        title: "Old proposal",
        body: "",
        author: fixture::BOB_ID,
        closed: true,
        labels: &[],
        branches: Some(("prompts/proposal-old", "main")),
        draft: false,
        merged: false,
    },
    Item {
        repo: PRIVATE,
        number: 1,
        title: "Private parser issue",
        body: "",
        author: fixture::ALICE_ID,
        closed: false,
        labels: &[],
        branches: None,
        draft: false,
        merged: false,
    },
    Item {
        repo: PRIVATE,
        number: 2,
        title: "Private proposal",
        body: "",
        author: fixture::ALICE_ID,
        closed: false,
        labels: &[],
        branches: Some(("prompts/proposal-secret", "main")),
        draft: false,
        merged: false,
    },
    Item {
        repo: NOTES,
        number: 1,
        title: "Erin notes",
        body: "",
        author: ERIN_ID,
        closed: false,
        labels: &[],
        branches: None,
        draft: false,
        merged: false,
    },
];

fn search_parents(r: &mut Registrar<'_>) {
    r.gql.object::<Issue>("PullRequest");
    r.gql.object::<Issue>("Issue");
}

fn label(tx: &mut TxMut<'_>, name: &str) -> Result<i64, ApiError> {
    let name = name.to_ascii_lowercase();
    if let Some(l) = tx.table::<Labels>().by_name(PUBLIC, &name) {
        return Ok(l.id);
    }
    let id = tx.next_id();
    tx.table_mut::<Labels>().insert(Label {
        id,
        node_id: node_id::entity(node_id::LABEL, id),
        repo_id: PUBLIC,
        name,
        color: "ededed".into(),
        description: None,
        default: false,
    })?;
    Ok(id)
}

fn insert(tx: &mut TxMut<'_>, age: i64, item: &Item) -> Result<(), ApiError> {
    let id = tx.next_id();
    let label_ids = item
        .labels
        .iter()
        .map(|name| label(tx, name))
        .collect::<Result<Vec<_>, _>>()?;
    let pull = match item.branches {
        Some((head, base)) => {
            let pull_id = tx.next_id();
            let branch = |name: &str, sha: String| PullRef {
                repo_id: Some(item.repo),
                ref_name: name.into(),
                sha,
            };
            Some(Pull {
                id: pull_id,
                node_id: node_id::entity(node_id::PULL_REQUEST, pull_id),
                head: branch(head, format!("{pull_id:040x}")),
                base: branch(base, "0".repeat(40)),
                draft: item.draft,
                merged_at: item.merged.then_some(Timestamp::SEED),
                merge_commit_sha: None,
                merged_by: None,
                mergeable: None,
                rebaseable: None,
                maintainer_can_modify: false,
                requested_reviewers: vec![],
                requested_teams: vec![],
            })
        }
        None => None,
    };
    tx.table_mut::<Issues>().insert(Issue {
        id,
        node_id: node_id::entity(node_id::ISSUE, id),
        repo_id: item.repo,
        number: item.number,
        title: item.title.into(),
        body: Some(item.body.into()).filter(|b: &String| !b.is_empty()),
        user_id: item.author,
        state: if item.closed {
            IssueState::Closed
        } else {
            IssueState::Open
        },
        state_reason: None,
        locked: false,
        active_lock_reason: None,
        label_ids,
        assignee_ids: vec![],
        closed_by: None,
        created_at: Timestamp::SEED.plus_seconds(age),
        updated_at: Timestamp::SEED.plus_seconds(1000 - age),
        closed_at: item.closed.then_some(Timestamp::SEED),
        last_edited_at: None,
        pull,
    })?;
    Ok(())
}

fn review_comment(tx: &mut TxMut<'_>) -> Result<(), ApiError> {
    let pull = tx
        .table::<Issues>()
        .by_number(PUBLIC, 3)
        .map(|i| i.id)
        .ok_or_else(ApiError::not_found)?;
    tx.table_mut::<ReviewComments>().insert(ReviewComment {
        id: REVIEW_COMMENT_ID,
        node_id: node_id::entity(node_id::REVIEW_COMMENT, REVIEW_COMMENT_ID),
        repo_id: PUBLIC,
        issue_id: pull,
        review_id: None,
        thread_id: REVIEW_COMMENT_ID,
        in_reply_to_id: None,
        user_id: fixture::ALICE_ID,
        body: "Thanks for the grammar fix".into(),
        path: "src/parser.rs".into(),
        diff_hunk: "@@ -0,0 +1 @@\n+fix".into(),
        commit_id: "0".repeat(40),
        original_commit_id: "0".repeat(40),
        line: Some(1),
        original_line: Some(1),
        start_line: None,
        original_start_line: None,
        side: Some(Side::Right),
        start_side: None,
        position: Some(1),
        original_position: Some(1),
        subject_type: SubjectType::Line,
        via_app_id: None,
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
        last_edited_at: None,
    })?;
    Ok(())
}

async fn server() -> TestServer {
    let server = TestServer::builder()
        .register(hubdouble_api_search::register)
        .register(|r| hubdouble_api_pulls::register_tables(r.store))
        .register(search_parents)
        .fixture()
        .entry(json!({"kind": "user", "id": 1004, "login": "dave",
                      "tokens": [{"token": DAVE_TOKEN}]}))
        .entry(json!({"kind": "user", "id": ERIN_ID, "login": "erin"}))
        .entry(
            json!({"kind": "repository", "id": NOTES, "owner": "erin", "name": "notes",
                      "visibility": "public", "has_issues": true}),
        )
        .start()
        .await;
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            for (age, item) in (1..).zip(ITEMS) {
                insert(tx, age, item)?;
            }
            let id = tx.next_id();
            let installation = Token {
                id,
                token: INSTALLATION_TOKEN.into(),
                kind: TokenKind::Installation,
                app_id: Some(fixture::APP_ID),
                installation_id: Some(fixture::INSTALLATION_ID),
                user_id: None,
                repo_ids: None,
                permissions: [
                    ("issues".into(), Access::Read),
                    ("metadata".into(), Access::Read),
                ]
                .into(),
                scopes: vec![],
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: Timestamp::SEED,
            };
            let user = Token {
                id: tx.next_id(),
                token: APP_USER_TOKEN.into(),
                kind: TokenKind::User,
                installation_id: None,
                user_id: Some(fixture::ALICE_ID),
                ..installation.clone()
            };
            tx.table_mut::<Tokens>().insert(installation)?;
            tx.table_mut::<Tokens>().insert(user)?;
            review_comment(tx)?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the search records: {e}"));
    server
}

async fn search(server: &TestServer, token: &str, query: &str, after: Option<&str>) -> Value {
    let api = Graphql::new(GoGithub::new(server).with_token(token));
    let vars = json!({"query": query, "first": 50, "after": after});
    let body = api.query(SEARCH, &vars).await.json();
    assert_eq!(body.get("errors"), None, "{query}: {body}");
    body["data"]["search"].clone()
}

async fn titles(server: &TestServer, token: &str, query: &str) -> Vec<String> {
    let found = search(server, token, query, None).await;
    found["nodes"]
        .as_array()
        .unwrap_or_else(|| panic!("{query}: no nodes in {found}"))
        .iter()
        .map(|n| n["title"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[tokio::test]
async fn proposals_search_finds_open_and_closed_proposal_pulls_of_one_repository() {
    // Given pulls on proposal branches in two repositories, and other pulls and issues
    let server = server().await;

    // When the client's proposals search runs (internal/proposals/proposals.go:385)
    let found = search(
        &server,
        fixture::ALICE_TOKEN,
        "repo:acme/public is:pr head:prompts/proposal- sort:updated-desc",
        None,
    )
    .await;

    // Then only that repository's proposal pulls come back, the latest update first
    assert_eq!(found["issueCount"], 3);
    assert_eq!(
        found["nodes"],
        json!([
            {"__typename": "PullRequest", "title": "Proposal alpha"},
            {"__typename": "PullRequest", "title": "Proposal beta"},
            {"__typename": "PullRequest", "title": "Old proposal"},
        ])
    );
}

#[tokio::test]
async fn every_qualifier_narrows_the_results() {
    // Given records that each match only some qualifiers
    let server = server().await;
    let cases: &[(&str, &[&str])] = &[
        (
            "repo:acme/public is:issue",
            &["Write docs", "Parser crashes"],
        ),
        (
            "repo:acme/public is:pr is:open",
            &["Proposal beta", "Proposal alpha"],
        ),
        (
            "repo:acme/public is:closed",
            &["Old proposal", "Write docs", "Fix the parser"],
        ),
        ("repo:acme/public is:merged", &["Fix the parser"]),
        ("repo:acme/public is:draft", &["Proposal beta"]),
        ("repo:acme/public base:develop", &["Fix the parser"]),
        ("repo:acme/public base:DEV", &["Fix the parser"]),
        ("repo:acme/public base:velop", &[]),
        (
            "repo:acme/public base:dev base:ma",
            &[
                "Old proposal",
                "Fix the parser",
                "Proposal beta",
                "Proposal alpha",
            ],
        ),
        (
            "repo:acme/public author:bob",
            &["Old proposal", "Fix the parser", "Proposal alpha"],
        ),
        (
            "repo:acme/public label:BUG",
            &["Parser crashes", "Fix the parser"],
        ),
        (
            r#"repo:acme/public label:bug label:"good first issue""#,
            &["Parser crashes"],
        ),
        (
            r#"repo:acme/public label:docs,"good first issue""#,
            &["Write docs", "Parser crashes"],
        ),
        (
            "repo:acme/public parser",
            &["Parser crashes", "Fix the parser", "Write docs"],
        ),
        (
            "repo:acme/public parser in:title",
            &["Parser crashes", "Fix the parser"],
        ),
        ("repo:acme/public parser in:body", &["Write docs"]),
        (r#"repo:acme/public "fails on""#, &["Parser crashes"]),
        (r#"repo:acme/public "crashes it""#, &[]),
        (
            "org:acme is:issue parser in:title",
            &["Private parser issue", "Parser crashes"],
        ),
        (
            "repo:acme/private user:nobody is:issue parser in:title",
            &["Private parser issue"],
        ),
        (
            "repo:acme/public org:acme is:issue parser in:title",
            &["Private parser issue", "Parser crashes"],
        ),
        (
            "repo:acme/public is:pr head:prompts/proposal- sort:created-asc",
            &["Proposal alpha", "Proposal beta", "Old proposal"],
        ),
    ];
    for (query, expected) in cases {
        // When the query runs as an admin of every repository
        let found = titles(&server, fixture::ALICE_TOKEN, query).await;

        // Then exactly the matching records come back, in the expected order, and a quoted
        // phrase matches only inside one title or body, as live GitHub left out a pull request
        // of octocat/Hello-World whose phrase ran from the end of its title into its body
        assert_eq!(found, *expected, "{query}");
    }
}

#[tokio::test]
async fn first_and_after_page_through_the_results() {
    // Given three proposal pulls
    let server = server().await;
    let query = "repo:acme/public is:pr head:prompts/proposal- sort:updated-desc";
    let api = Graphql::new(GoGithub::new(&server).with_token(fixture::ALICE_TOKEN));

    // When the first page holds one result, and the next page starts after it
    let first = api
        .query(SEARCH, &json!({"query": query, "first": 1}))
        .await
        .json()["data"]["search"]
        .clone();
    let cursor = first["pageInfo"]["endCursor"].as_str().unwrap_or_default();
    let next = search(&server, fixture::ALICE_TOKEN, query, Some(cursor)).await;

    // Then the count covers every result and the pages do not overlap
    assert_eq!(first["issueCount"], 3);
    assert_eq!(first["pageInfo"]["hasNextPage"], true);
    assert_eq!(first["nodes"][0]["title"], "Proposal alpha");
    assert_eq!(next["nodes"][0]["title"], "Proposal beta");
    assert_eq!(next["nodes"].as_array().map(Vec::len), Some(2));
}

#[tokio::test]
async fn hidden_repositories_never_appear() {
    // Given a user without a role on the private repository
    let server = server().await;

    // When that user searches the org and names the private repository
    let org = titles(&server, DAVE_TOKEN, "org:acme parser in:title").await;
    let named = search(&server, DAVE_TOKEN, "repo:acme/private", None).await;

    // Then only public records come back, and the private repository answers no results
    assert_eq!(org, ["Parser crashes", "Fix the parser"]);
    assert_eq!(named["issueCount"], 0);
    assert_eq!(named["nodes"], json!([]));
}

#[tokio::test]
async fn an_installation_sees_only_its_repositories_and_granted_kinds() {
    // Given an installation on the public repository only, with issues but not pull_requests
    let server = server().await;

    // When it searches the whole org
    let found = titles(&server, INSTALLATION_TOKEN, "org:acme parser in:title").await;

    // Then it finds the public issue, but neither the pull nor the private issue
    assert_eq!(found, ["Parser crashes"]);
}

async fn rest(server: &TestServer, token: Option<&str>, query: &str, accept: &str) -> Answer {
    let client = match token {
        Some(token) => GoGithub::new(server).with_token(token),
        None => GoGithub::new(server),
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        header::ACCEPT,
        HeaderValue::from_str(accept).unwrap_or_else(|e| panic!("accept {accept}: {e}")),
    );
    client
        .call_headers(Method::GET, &format!("search/issues?{query}"), headers)
        .await
}

async fn rest_json(server: &TestServer, query: &str) -> Value {
    let answer = rest(
        server,
        Some(fixture::ALICE_TOKEN),
        query,
        "application/vnd.github+json",
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK, "{query}: {}", answer.json());
    answer.json()
}

fn item_titles(found: &Value) -> Vec<&str> {
    found["items"]
        .as_array()
        .unwrap_or_else(|| panic!("no items in {found}"))
        .iter()
        .map(|i| i["title"].as_str().unwrap_or_default())
        .collect()
}

#[tokio::test]
async fn rest_search_pages_the_matches_with_a_score() {
    // Given three proposal pulls
    let server = server().await;
    let proposals = "q=repo:acme/public+is:pr+head:prompts/proposal-";

    // When the first page of two is read by the latest update
    let answer = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        &format!("{proposals}&sort=updated&order=desc&per_page=2"),
        "application/vnd.github+json",
    )
    .await;

    // Then it holds two of three lexical matches, each scored and with the null body of an
    // issue with no body, in the search rate limit of a signed-in caller
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.header("x-ratelimit-resource"), "search");
    assert_eq!(answer.header("x-ratelimit-limit"), "30");
    let minute = (Timestamp::SEED.unix() + 60).to_string();
    assert_eq!(answer.header("x-ratelimit-reset"), minute);
    assert!(answer.header("link").contains("rel=\"next\""), "{answer:?}");
    let found = answer.json();
    assert_eq!(found["total_count"], 3);
    assert_eq!(found["incomplete_results"], false);
    assert_eq!(found["search_type"], "lexical");
    assert_eq!(item_titles(&found), ["Proposal alpha", "Proposal beta"]);
    let first = &found["items"][0];
    assert_eq!(first["score"], 1.0);
    assert_eq!(first["body"], Value::Null, "{first}");
    assert_eq!(first.get("closed_by"), None, "{first}");
    assert!(first["pull_request"]["url"].is_string(), "{first}");

    // Then the second page holds the third, and order alone keeps the default order, as the
    // docs ignore it without sort
    let next = rest_json(
        &server,
        &format!("{proposals}&sort=updated&order=desc&per_page=2&page=2"),
    )
    .await;
    assert_eq!(item_titles(&next), ["Old proposal"]);
    let unsorted = rest_json(&server, &format!("{proposals}&order=asc")).await;
    assert_eq!(
        item_titles(&unsorted),
        ["Old proposal", "Proposal beta", "Proposal alpha"]
    );
    let oldest = rest_json(&server, &format!("{proposals}&sort=created&order=asc")).await;
    assert_eq!(
        item_titles(&oldest),
        ["Proposal alpha", "Proposal beta", "Old proposal"]
    );

    // When the same search runs without a token
    let anonymous = rest(&server, None, proposals, "application/vnd.github+json").await;

    // Then it finds the same pulls in the anonymous search limit of 10 a minute
    assert_eq!(anonymous.status, StatusCode::OK);
    assert_eq!(anonymous.json()["total_count"], 3);
    assert_eq!(anonymous.header("x-ratelimit-limit"), "10");
    assert_eq!(anonymous.header("x-ratelimit-reset"), minute);
}

#[tokio::test]
async fn rest_search_refuses_a_missing_long_or_overloaded_query_and_a_page_past_1000() {
    // Given the search records
    let server = server().await;
    let long = vec!["word"; 60].join("+");
    let parens = "(".repeat(300);
    let operators = "a+OR+b+OR+c+OR+d+OR+e+OR+f+OR+g";
    for (query, code) in [
        (String::new(), "missing"),
        ("q=".to_owned(), "missing"),
        (format!("q={long}+repo:acme/public"), "invalid"),
        (format!("q={parens}label:bug+repo:acme/public"), "invalid"),
        (format!("q={operators}+repo:acme/public"), "invalid"),
    ] {
        // When the query is missing, longer than 256 characters, also with parentheses before
        // a qualifier, which live GitHub counts as text, or has six operators
        let answer = rest(
            &server,
            Some(fixture::ALICE_TOKEN),
            &query,
            "application/vnd.github+json",
        )
        .await;

        // Then GitHub's validation error names the query
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        let error = &answer.json()["errors"][0];
        assert_eq!(
            (&error["resource"], &error["field"], &error["code"]),
            (&json!("Search"), &json!("q"), &json!(code)),
            "{query}"
        );
    }

    // When a page starts at the thousandth result, or just before it
    let past = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        "q=repo:acme/public&per_page=100&page=11",
        "application/vnd.github+json",
    )
    .await;
    let last = rest_json(&server, "q=repo:acme/public&page=34").await;

    // Then only the first thousand results are served, as live GitHub answers
    assert_eq!(past.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(last["items"], json!([]));
}

#[tokio::test]
async fn graphql_search_refuses_a_text_longer_than_256_characters() {
    // Given the search records, GitHub's documented limit of 256 characters for the text of a
    // search, which leaves out qualifiers and operators, and live REST searches, which count
    // the parentheses of the text
    let server = server().await;
    let api = Graphql::new(GoGithub::new(&server).with_token(fixture::ALICE_TOKEN));
    let words = vec!["word"; 51].join(" ");
    let (open, close) = ("(".repeat(130), ")".repeat(130));
    for (text, refused) in [
        (format!("{words} x"), false),
        (format!("{words} AND x"), false),
        (format!("\"{}\"", vec!["word"; 60].join(" ")), true),
        (format!("({words} x)"), true),
        (format!("( {words} )"), true),
        (format!("({words})"), false),
        (format!("x {open}AND{close} y"), true),
        (format!("x {open}label:bug{close}"), true),
    ] {
        // When the text is searched through GraphQL
        let query = format!("repo:acme/public {text}");
        let answer = api
            .query(SEARCH, &json!({"query": query, "first": 50}))
            .await;

        // Then a text over 256 characters is refused on the search field
        let error = &answer.json()["errors"][0];
        if refused {
            assert_eq!(
                (&error["type"], &error["path"]),
                (&json!("UNPROCESSABLE"), &json!(["search"])),
                "{text}"
            );
        } else {
            assert_eq!(answer.json().get("errors"), None, "{text}");
        }
    }
}

#[tokio::test]
async fn rest_search_refuses_a_person_qualifier_key_of_only_unknown_users() {
    // Given the search records
    let server = server().await;
    let json = "application/vnd.github+json";
    for (token, query, status) in [
        (
            Some(fixture::ALICE_TOKEN),
            "repo:acme/public+author:nobody-at-all",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            Some(fixture::ALICE_TOKEN),
            "repo:acme/public+-assignee:nobody-at-all",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            Some(fixture::ALICE_TOKEN),
            "repo:acme/public+author:alice+assignee:nobody-at-all",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            Some(fixture::ALICE_TOKEN),
            "repo:acme/public+author:alice+author:nobody-at-all",
            StatusCode::OK,
        ),
        (
            Some(fixture::ALICE_TOKEN),
            "repo:acme/public+(author:nobody-at-all",
            StatusCode::OK,
        ),
        (
            None,
            "repo:acme/public+author:@me",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            Some(fixture::ALICE_TOKEN),
            "repo:acme/public+author:@me",
            StatusCode::OK,
        ),
        (None, "user:@me+parser", StatusCode::UNPROCESSABLE_ENTITY),
        (
            Some(fixture::ALICE_TOKEN),
            "user:@me+parser",
            StatusCode::OK,
        ),
    ] {
        // When the query names users by person qualifiers or as the owner
        let answer = rest(&server, token, &format!("q={query}"), json).await;

        // Then a key whose every login is unknown is refused, one known login of a key is
        // enough, a word that starts with a parenthesis is text, and @me is the signed-in user,
        // as live GitHub answered for octocat/Hello-World
        assert_eq!(answer.status, status, "{query}: {}", answer.json());
        if status == StatusCode::UNPROCESSABLE_ENTITY {
            let error = &answer.json()["errors"][0];
            assert_eq!(
                (&error["resource"], &error["field"], &error["code"]),
                (&json!("Search"), &json!("q"), &json!("invalid")),
                "{query}"
            );
        }
    }
}

#[tokio::test]
async fn a_text_search_without_a_known_sort_puts_title_matches_first() {
    // Given parser in the titles of two records and in the body of a newer one
    let server = server().await;

    // When a search for parser gives no sort, a sort in capitals, and a sort by creation time,
    // also with an order in capitals
    let best = rest_json(&server, "q=repo:acme/public+parser").await;
    let capitals = rest_json(&server, "q=repo:acme/public+parser&sort=CREATED").await;
    let created = rest_json(&server, "q=repo:acme/public+parser&sort=created").await;
    let upper_order = rest_json(&server, "q=repo:acme/public+parser&sort=created&order=ASC").await;

    // Then the best match puts the title matches before the body match, as live searches of
    // octocat/Hello-World and octocat/Spoon-Knife did, also for a sort in capitals, and the
    // sort by creation does not and is newest first for an order in capitals, as live
    // octocat/Hello-World searches ignored sort=CREATED and order=ASC
    let best_order = ["Parser crashes", "Fix the parser", "Write docs"];
    let newest_first = ["Write docs", "Parser crashes", "Fix the parser"];
    assert_eq!(item_titles(&best), best_order);
    assert_eq!(item_titles(&capitals), best_order);
    assert_eq!(item_titles(&created), newest_first);
    assert_eq!(item_titles(&upper_order), newest_first);
}

#[tokio::test]
async fn operator_words_in_a_quoted_phrase_do_not_count_as_operators() {
    // Given the search records
    let server = server().await;

    // When a quoted phrase holds six AND words
    let answer = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        "q=%22a+AND+AND+AND+AND+AND+AND+b%22+repo:acme/public",
        "application/vnd.github+json",
    )
    .await;

    // Then the phrase is text, as live GitHub answered 200 for the same phrase on
    // octocat/Hello-World
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
}

#[tokio::test]
async fn a_page_that_starts_before_the_thousandth_result_is_served_in_full() {
    // Given 1100 issues that match one word
    let server = server().await;
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            for number in 100..1200 {
                let item = Item {
                    repo: PUBLIC,
                    number,
                    title: "Bulk item",
                    body: "",
                    author: fixture::ALICE_ID,
                    closed: false,
                    labels: &[],
                    branches: None,
                    draft: false,
                    merged: false,
                };
                insert(tx, number, &item)?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the bulk issues: {e:?}"));

    // When page 34 of 30 is read, which starts at result 991
    let answer = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        "q=bulk+repo:acme/public&per_page=30&page=34",
        "application/vnd.github+json",
    )
    .await;

    // Then it holds all 30 items, as live GitHub served page 34 of 30 of cli/cli issues, and the
    // last page is still the one that holds the thousandth result
    assert_eq!(answer.status, StatusCode::OK);
    let found = answer.json();
    assert_eq!(found["total_count"], 1100);
    assert_eq!(found["items"].as_array().map(Vec::len), Some(30));
    assert!(
        !answer.header("link").contains("rel=\"next\""),
        "{answer:?}"
    );
}

#[tokio::test]
async fn a_search_of_only_unknown_or_hidden_repositories_and_users_is_refused() {
    // Given the search records, where dave cannot read acme/private
    let server = server().await;
    let json = "application/vnd.github+json";

    for (token, query) in [
        (fixture::ALICE_TOKEN, "q=parser+repo:acme/nothing"),
        (fixture::ALICE_TOKEN, "q=parser+user:no-such-user"),
        (DAVE_TOKEN, "q=parser+repo:acme/private"),
    ] {
        // When every listed repository or user is unknown or hidden
        let answer = rest(&server, Some(token), query, json).await;

        // Then GitHub's validation error names the query
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        let error = &answer.json()["errors"][0];
        assert_eq!(
            (&error["resource"], &error["field"], &error["code"]),
            (&json!("Search"), &json!("q"), &json!("invalid")),
            "{query}"
        );
    }

    // When one listed repository is known
    let some = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        "q=parser+repo:acme/nothing+repo:acme/public+is:issue",
        json,
    )
    .await;

    // Then the unknown one is left out, as live GitHub answers
    assert_eq!(some.status, StatusCode::OK, "{}", some.json());
    assert_eq!(item_titles(&some.json()), ["Parser crashes", "Write docs"]);
}

#[tokio::test]
async fn words_join_with_and_or_and_not_as_github_joins_them() {
    // Given the search records
    let server = server().await;
    let proposals: &[&str] = &["Old proposal", "Proposal beta", "Proposal alpha"];
    let parser: &[&str] = &["Parser crashes", "Fix the parser", "Write docs"];
    let cases: &[(&str, &[&str])] = &[
        ("repo:acme/public proposal AND alpha", &["Proposal alpha"]),
        ("repo:acme/public proposal alpha OR parser", proposals),
        ("repo:acme/public proposal (alpha OR beta)", proposals),
        (
            "repo:acme/public alpha OR beta",
            &["Proposal beta", "Proposal alpha"],
        ),
        ("repo:acme/public parser AND crashes OR proposal", parser),
        (
            "repo:acme/public proposal OR parser AND crashes",
            &["Parser crashes"],
        ),
        ("repo:acme/public alpha OR proposal AND parser", &[]),
        (
            "repo:acme/public parser OR NOT crashes",
            &["Fix the parser", "Write docs"],
        ),
        (
            "repo:acme/public NOT crashes OR parser",
            &["Fix the parser", "Write docs"],
        ),
        (
            "repo:acme/public proposal NOT beta",
            &["Old proposal", "Proposal alpha"],
        ),
        (
            "repo:acme/public (is:pr OR parser)",
            &["Parser crashes", "Fix the parser", "Write docs"],
        ),
        ("repo:acme/public is:pr (is:open)", &[]),
        (
            "repo:acme/public is:pr NOT (is:open)",
            &[
                "Old proposal",
                "Fix the parser",
                "Proposal beta",
                "Proposal alpha",
            ],
        ),
    ];
    for (query, expected) in cases {
        // When the query runs through GraphQL
        let found = titles(&server, fixture::ALICE_TOKEN, query).await;

        // Then a word beside OR finds nothing more when a word without OR stands in the
        // search, AND makes the word before it required, NOT leaves out only the word after
        // it, and a qualifier in a word that starts with a parenthesis is text, as live
        // searches of octocat/Hello-World gave on 2026-12-01: must created OR readme and
        // must (created OR readme) found the 20 of must, created (must OR readme) and
        // created must OR readme the 3072 of created, must AND readme OR created found 20,
        // must OR readme AND created the 31 of readme created, must OR NOT readme 8 and
        // NOT must OR readme 907, (is:pr OR readme) found what readme found, is:pr (is:open)
        // found 1 of the 1404 of is:pr is:open, and is:pr NOT (is:open) found 2123 of the
        // 2124 of is:pr
        assert_eq!(found, *expected, "{query}");
    }

    for (query, expected) in [
        ("proposal+alpha+OR+beta", proposals),
        ("alpha+OR+beta", &["Proposal beta", "Proposal alpha"][..]),
    ] {
        // When an OR query runs through REST
        let found = rest_json(&server, &format!("q=repo:acme/public+{query}")).await;

        // Then it finds the same records
        assert_eq!(item_titles(&found), expected, "{query}");
    }
}

#[tokio::test]
async fn words_without_an_operator_between_them_share_one_field_once_the_text_holds_one() {
    // Given Parser crashes, with crashes in its title and fails in its body
    let server = server().await;
    let crashes: &[&str] = &["Parser crashes"];
    for (query, expected) in [
        ("crashes+fails", crashes),
        ("crashes+fails+NOT+zzz", &[]),
        ("crashes+fails+zzz+OR+zzz", &[]),
        ("crashes+fails+parser+AND+parser", &[]),
        ("crashes+fails+AND+parser", crashes),
        ("parser+crashes+NOT+zzz", crashes),
        ("zzz+OR+crashes+fails", crashes),
        ("crashes+fails+OR+zzz", crashes),
        ("crashes+()+fails+NOT+zzz", &[]),
        ("crashes+%22%22+fails+NOT+zzz", crashes),
        ("crashes+---+fails+NOT+zzz", &[]),
        ("crashes+%22---%22+fails+NOT+zzz", crashes),
    ] {
        // When the words run through REST and GraphQL
        let rest = rest_json(&server, &format!("q=repo:acme/public+{query}")).await;
        let text = format!(
            "repo:acme/public {}",
            query.replace('+', " ").replace("%22", "\"")
        );
        let graphql = titles(&server, fixture::ALICE_TOKEN, &text).await;

        // Then the words count across fields without an operator, but once the text holds
        // AND, OR or NOT, a run of words that no AND or OR follows must stand in one field, as
        // a run cannot start right after AND, OR or NOT, as live octocat/Hello-World searches
        // on 2026-12-01 found the 31 of readme created, and the 19 that hold both in the
        // title, the body or the comments for readme created NOT zzzzqqq and
        // readme created zzzzqqq OR zzzzqqq, readme created hello AND hello found 4 where
        // readme created hello found 10, and readme created OR zzzzqqq found the 919 of
        // readme and zzzzqqq OR readme created the 3072 of created. An empty group inside a run
        // does not end it, but an empty quoted text does, as readme () created NOT zzzzqqq
        // found 19 and readme "" created NOT zzzzqqq found 31. A word of only punctuation
        // reads as an empty group, and quoted as an empty quoted text, as
        // readme --- created NOT zzzzqqq found 19 and readme "---" created NOT zzzzqqq 31
        assert_eq!(item_titles(&rest), expected, "{query}");
        assert_eq!(graphql, expected, "{query}");
    }
}

#[tokio::test]
async fn rest_search_applies_qualifiers_to_the_whole_search_and_joins_only_words() {
    // Given the search records
    let server = server().await;
    let parser = rest_json(&server, "q=parser").await;
    let cases: &[(&str, &[&str])] = &[
        (
            "repo:acme/public+NOT+is:pr+parser",
            &["Old proposal", "Proposal beta", "Proposal alpha"],
        ),
        (
            "repo:acme/public+(is:pr+OR+parser)",
            &["Parser crashes", "Fix the parser", "Write docs"],
        ),
        (
            "repo:acme/public+draft:maybe",
            &["Old proposal", "Fix the parser", "Proposal alpha"],
        ),
        ("repo:acme/public+parser+OR+is:pr", &[]),
        ("repo:acme/public+parser+AND+is:pr", &[]),
        ("repo:acme/public+is:pr+parser+OR", &[]),
        ("repo:acme/public+is:foo", &[]),
        (
            "repo:acme/public+parser+AND+NOT+crashes",
            &["Fix the parser", "Write docs"],
        ),
        ("repo:acme/public+NOT+NOT+parser", &[]),
        ("repo:acme/public+parser+NOT+NOT+crashes", &[]),
    ];
    for (query, expected) in cases {
        // When the query runs through REST
        let found = rest_json(&server, &format!("q={query}")).await;

        // Then a qualifier filters the whole search wherever it stands, unless a parenthesis
        // starts its word, an operator without a word on each side finds nothing, also NOT
        // before NOT, an unknown is: value finds nothing and an unknown draft: value reads as
        // false, as live searches of octocat/Hello-World gave, where must AND NOT readme found
        // 8 but NOT NOT readme and readme NOT NOT created found nothing
        assert_eq!(item_titles(&found), *expected, "{query}");
    }

    // When a repository that does not exist follows a parenthesis in an OR group
    let grouped = rest_json(&server, "q=(repo:acme/nothing+OR+parser)").await;

    // Then it is a word and not a target, so the search covers every repository, as live GitHub
    // answered 200 with the results of the other word alone
    assert_eq!(item_titles(&grouped), item_titles(&parser));

    for query in [
        "repo:acme/public+OR+repo:acme/private",
        "repo:acme/public+comments:many",
    ] {
        // When the words left are only operators, or a count qualifier is not a number
        let answer = rest(
            &server,
            Some(fixture::ALICE_TOKEN),
            &format!("q={query}"),
            "application/vnd.github+json",
        )
        .await;

        // Then GitHub's validation error names the query
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        let error = &answer.json()["errors"][0];
        assert_eq!(
            (&error["resource"], &error["field"], &error["code"]),
            (&json!("Search"), &json!("q"), &json!("invalid")),
            "{query}"
        );
    }
}

#[tokio::test]
async fn rest_search_reads_a_year_a_month_and_a_leap_day_as_dates() {
    // Given the search records
    let server = server().await;
    let titles = async |query: &str| {
        let query = query.replace('+', "%2B");
        let found = rest_json(&server, &format!("q=repo:acme/public+{query}")).await;
        item_titles(&found)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };

    // When a date names only a year or a month, alone, with an operator or in a range
    let year = titles("created:2026").await;

    // Then it covers that whole year or month, as live GitHub answered 200 with the same
    // results for created:2011 and created:2011-01-01..2011-12-31
    assert_ne!(year, Vec::<String>::new());
    for (short, full) in [
        ("created:2026", "created:2026-01-01..2026-12-31"),
        ("created:2026-01", "created:2026-01-01..2026-01-31"),
        ("created:<2027", "created:<2027-01-01"),
        ("created:>2025", "created:>2025-12-31"),
        ("created:2025..2026", "created:2025-01-01..2026-12-31"),
    ] {
        assert_eq!(titles(short).await, titles(full).await, "{short}");
    }

    // When a date is the leap day of a leap year
    let leap = rest_json(&server, "q=repo:acme/public+created:2024-02-29").await;

    // Then it is a date, as live GitHub answered 200 for created:2020-02-29
    assert!(leap["total_count"].is_u64(), "{leap}");

    // When a date is in the first or the last year that GitHub accepts, also when its zone
    // moves it out of that year
    // Then it is a date, as live created:1970-01-01, created:<=2970-12-31 and
    // created:1970-01-01T00:30:00+01:00 answered 200
    for edge in [
        "created:>=1970-01-01",
        "created:<=2970-12-31",
        "created:>=1970-01-01T00:30:00%2B01:00",
    ] {
        assert_eq!(titles(edge).await, year, "{edge}");
    }
}

#[tokio::test]
async fn rest_search_reads_times_zones_and_ranges_as_github_does() {
    // Given the search records, created a second apart from 2026-01-01T00:00:01Z
    let server = server().await;
    let titles = async |query: &str| {
        let query = query.replace('+', "%2B");
        let found = rest_json(&server, &format!("q=repo:acme/public+{query}")).await;
        item_titles(&found)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let year = titles("created:2026").await;

    // When a time leaves out its seconds or minutes, has a fraction or names a zone
    let later = titles("created:>=2026-01-01T00:00:03").await;

    // Then it reads as live searches of octocat/Hello-World did: a short time covers its hour
    // or minute, a fraction counts in milliseconds, and a zone is Z, +HH:MM, +HHMM or +HH up
    // to 18 hours
    assert!(!later.is_empty() && later != year, "{later:?}");
    for (time, same) in [
        (
            "created:2026-01-01T00",
            "created:2026-01-01T00:00:00..2026-01-01T00:59:59",
        ),
        (
            "created:2026-01-01T00:00",
            "created:2026-01-01T00:00:00..2026-01-01T00:00:59",
        ),
        (
            "created:>=2026-01-01T00:00:02.5",
            "created:>=2026-01-01T00:00:03",
        ),
        (
            "created:>=2026-01-01T00:00:03.0001",
            "created:>=2026-01-01T00:00:03",
        ),
        (
            "created:<=2026-01-01T00:00:03.5",
            "created:<=2026-01-01T00:00:03",
        ),
        (
            "created:>=2026-01-01T01:00:03+01:00",
            "created:>=2026-01-01T00:00:03",
        ),
        (
            "created:>=2026-01-01T01:00:03+0100",
            "created:>=2026-01-01T00:00:03",
        ),
        (
            "created:>=2026-01-01T01:00:03+01",
            "created:>=2026-01-01T00:00:03",
        ),
        (
            "created:>=2025-12-31T23:00:03-0100",
            "created:>=2026-01-01T00:00:03",
        ),
        (
            "created:>=2026-01-01T18:00:03+18:00",
            "created:>=2026-01-01T00:00:03Z",
        ),
    ] {
        assert_eq!(titles(time).await, titles(same).await, "{time}");
    }

    // When a range names its ends in the wrong order
    let between = titles("created:2026-01-01T00:00:02..2026-01-01T00:00:04").await;

    // Then its ends swap when the text of the first sorts after the second, as live
    // created:2011-05-10..2011-05-09 found the issue of 2011-05-09 and both orders of
    // created:2011-05-09T19..2011-05-09T19:00 missed the issue of 19:10
    assert!(!between.is_empty() && between != later, "{between:?}");
    assert_ne!(titles("updated:2026-01-01T00").await, Vec::<String>::new());
    for (reversed, same) in [
        (
            "created:2026-01-01T00:00:04..2026-01-01T00:00:02",
            "created:2026-01-01T00:00:02..2026-01-01T00:00:04",
        ),
        (
            "created:2026-01-01T00:00:04.5..2026-01-01T00:00:02",
            "created:2026-01-01T00:00:02..2026-01-01T00:00:04",
        ),
        ("created:2027..2025", "created:2025..2027"),
        (
            "updated:2026-01-01T00..2026-01-01T00:00",
            "updated:2026-01-01T00:00:00..2026-01-01T00:00:59",
        ),
    ] {
        assert_eq!(titles(reversed).await, titles(same).await, "{reversed}");
    }

    for time in [
        "created:>=2026-01-01T00:00:00+-1:00",
        "-created:>=2026-01-01T00:00:00+xx:yy",
        "created:2026-01-01T24:00:00",
        "created:>=2000-01-01T00:00:00+18:01",
        "created:>=2000-01-01T00:00:00z",
        "created:>=2000-01-01T00:00:00.",
        "created:>=2000-01-01T00:00:00.1234567891",
        "created:2026-01-01..",
        "created:..2027-01-01",
        "-created:2026-01-01..",
        "created:2026..",
        "created:2025-01-01..2026-01-01..2027-01-01",
        "created:x2026-01-01",
        "created:2026-01-01x",
        "created:20260101",
        "created:x2026-01-01..2027-01-01",
        "created:2026-01-01T00.5",
        "created:2026-01-01T00.Z",
        "created:2026-01-01T00:00.5%2B01:00",
        "created:2026-01-01T00:00.55z",
    ] {
        // When the time has a form that GitHub's validation lets through but its search
        // cannot read: hour 24, a fraction without digits, past nanoseconds or after the
        // hour or minute other than one digit and Z, another zone, an empty range end, a
        // range of three dates, or a day with text around it or without its dashes
        // Then the search finds nothing, also when negated, as live answers had no results
        assert_eq!(titles(time).await, Vec::<String>::new(), "{time}");
    }
}

#[tokio::test]
async fn rest_search_reads_bad_and_repeated_qualifier_values_as_github_does() {
    // Given the search records and the searches that each case must equal
    let server = server().await;
    let titles = async |query: &str| {
        let found = rest_json(&server, &format!("q={query}")).await;
        item_titles(&found)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let all = titles("repo:acme/public").await;
    let pulls = titles("repo:acme/public+is:pr").await;
    let issues = titles("repo:acme/public+is:issue").await;
    let open = titles("repo:acme/public+is:open").await;
    let closed = titles("repo:acme/public+is:closed").await;
    let parser = titles("repo:acme/public+parser").await;
    let elsewhere = titles("-repo:acme/public").await;
    let outside = titles("-user:acme").await;
    let erins = titles("user:erin").await;
    let merged = titles("repo:acme/public+is:merged").await;
    let unmerged = titles("repo:acme/public+is:unmerged").await;
    let not_merged = titles("repo:acme/public+-is:merged").await;
    let not_unmerged = titles("repo:acme/public+-is:unmerged").await;
    let cases: &[(&str, &[String])] = &[
        ("repo:acme/public+is:merged+-is:unmerged", &not_unmerged),
        ("repo:acme/public+-is:unmerged+is:merged", &not_unmerged),
        ("repo:acme/public+-is:merged+is:merged", &not_merged),
        ("repo:acme/public+is:merged+is:unmerged", &unmerged),
        ("repo:acme/public+is:unmerged+is:merged", &merged),
        ("repo:acme/public+-is:merged+-is:unmerged", &not_unmerged),
        ("repo:acme/public+-is:unmerged+-is:merged", &not_merged),
        ("user:acme+-user:acme", &outside),
        ("repo:acme/public+-user:acme", &outside),
        ("user:acme+user:erin+-user:acme", &erins),
        ("repo:acme/public+is:issue+is:pr", &pulls),
        ("repo:acme/public+type:pr+type:issue", &issues),
        ("repo:acme/public+is:pr+type:issue", &pulls),
        ("repo:acme/public+type:issue+is:pr", &pulls),
        ("repo:acme/public+is:open+is:closed", &closed),
        ("repo:acme/public+is:closed+is:open", &open),
        ("repo:acme/public+state:open+is:closed", &closed),
        ("repo:acme/public+is:open+-state:open", &open),
        ("repo:acme/public+-state:open", &closed),
        ("repo:acme/public+state:open+-state:open", &closed),
        ("repo:acme/public+-state:open+state:open", &closed),
        ("repo:acme/public+state:closed+state:open", &all),
        ("repo:acme/public+-is:pr", &all),
        ("repo:acme/public+-type:pr", &all),
        ("repo:acme/public+-is:open", &all),
        ("repo:acme/public+is:pr+-is:issue", &pulls),
        ("repo:acme/public+is:open+-is:open", &open),
        ("repo:acme/public+no:zzz", &all),
        ("repo:acme/public+-review:zzz", &all),
        ("repo:acme/public+-is:zzz", &all),
        ("repo:acme/public+review:zzz", &[]),
        ("repo:acme/public+state:zzz", &[]),
        ("repo:acme/public+reason:zzz", &[]),
        ("repo:acme/public+in:foo+parser", &parser),
        (
            "repo:acme/public+repo:acme/private+-repo:acme/private",
            &all,
        ),
        ("repo:acme/public+-repo:acme/public", &elsewhere),
        (
            "repo:acme/public+-repo:acme/public+repo:acme/nothing",
            &elsewhere,
        ),
    ];
    assert_ne!(pulls, issues);
    assert_ne!(open, closed);
    assert_eq!(outside, ["Erin notes"]);
    assert!(!merged.is_empty() && !unmerged.is_empty());
    assert_ne!(not_merged, not_unmerged);
    for (query, expected) in cases {
        // When the query runs through REST
        let found = titles(query).await;

        // Then a negated is:merged or is:unmerged beats a positive one and otherwise the last
        // one wins, is: beats type: and state:, the last is: or type: value wins, state: values
        // add up and a negated state: beats them, a bad value of no: or in: is ignored, a
        // bad value of review:, state:, reason: or is: finds nothing and its
        // negation is ignored, and an excluded repository or owner leaves the scope, which
        // widens to every other repository when no named one is left, as live searches of
        // octocat/Hello-World, octocat/Spoon-Knife and the octocat and github owners gave
        assert_eq!(found, *expected, "{query}");
    }

    // When assignee:* asks for any assignee
    let assigned = rest_json(&server, "q=repo:acme/public+assignee:*").await;

    // Then it is no unknown user, as live GitHub answered 200
    assert!(assigned["total_count"].is_u64(), "{assigned}");
}

#[tokio::test]
async fn an_unknown_state_value_finds_nothing_unless_a_known_state_gives_the_state() {
    // Given the open, closed and all items of acme/public
    let server = server().await;
    let titles = async |query: &str| {
        let found = rest_json(&server, &format!("q=repo:acme/public+{query}")).await;
        item_titles(&found)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let (open, closed) = (titles("is:open").await, titles("is:closed").await);
    let all = titles("").await;
    let cases: &[(&str, &[String])] = &[
        ("state:CLOSED+state:open", &open),
        ("state:open+state:CLOSED", &open),
        ("state:zzz+state:open", &open),
        ("state:CLOSED+is:open", &open),
        ("state:zzz+is:open", &open),
        ("state:zzz+is:closed", &closed),
        ("state:CLOSED+state:closed+state:open", &all),
        ("state:zzz+-state:zzz", &all),
        ("-state:zzz+state:zzz", &all),
        ("state:CLOSED+-state:CLOSED", &all),
        ("state:zzz+state:open+-state:closed", &open),
        ("state:zzz+-state:zzz+-state:open", &closed),
        ("state:CLOSED", &[]),
        ("state:CLOSED+-state:closed", &[]),
        ("state:Zzz+-state:zzz", &[]),
        ("state:zzz+-state:yyy", &[]),
        ("state:zzz+state:open+-state:open", &[]),
        ("state:zzz+is:merged", &[]),
        ("is:zzz+is:open", &[]),
        ("is:open+is:zzz", &[]),
        ("type:zzz+type:issue", &[]),
        ("type:issue+type:zzz", &[]),
        ("is:zzz+state:open", &[]),
    ];
    assert!(!open.is_empty() && !closed.is_empty() && open != all);
    for (query, expected) in cases {
        // When a query with an unknown state:, is: or type: value runs through REST
        let found = titles(query).await;

        // Then a negated state: drops each positive state: of the same value in the same case,
        // and an unknown state: value left gives way to is:open or is:closed or to a positive
        // state: with a known value left, in any order, but not to a negated state: or
        // is:merged, while an unknown is: or type: value finds nothing beside any other, as
        // live jquery/jquery searches found the 72 issues of is:issue state:open for
        // state:CLOSED state:open, state:open state:CLOSED, state:zzz state:open and
        // state:CLOSED is:open, the 98 items of is:open for state:zzz is:open and state:zzz
        // state:open -state:closed, the 5566 of is:closed for state:zzz is:closed and
        // state:zzz -state:zzz -state:open, all 2394 issues for state:CLOSED state:closed
        // state:open, all 5664 items for state:zzz -state:zzz in either order and for
        // state:CLOSED -state:CLOSED, and none for state:CLOSED, state:CLOSED -state:closed,
        // state:Zzz -state:zzz, state:zzz -state:yyy, state:zzz state:open -state:open,
        // state:zzz is:merged, is:zzz is:open, is:open is:zzz, type:zzz type:issue,
        // type:issue type:zzz and is:zzz state:open
        assert_eq!(found, *expected, "{query}");
    }
}

async fn server_with_close_reasons() -> TestServer {
    let server = server().await;
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            for (number, title, closed, reason) in [
                (7, "Not planned", true, StateReason::NotPlanned),
                (8, "Duplicate", true, StateReason::Duplicate),
                (9, "Reopened", false, StateReason::Reopened),
            ] {
                let item = Item {
                    repo: PUBLIC,
                    number,
                    title,
                    body: "",
                    author: fixture::ALICE_ID,
                    closed,
                    labels: &[],
                    branches: None,
                    draft: false,
                    merged: false,
                };
                insert(tx, number, &item)?;
                let issue = tx
                    .table::<Issues>()
                    .by_number(PUBLIC, number)
                    .map(|i| Issue {
                        state_reason: Some(reason),
                        ..(**i).clone()
                    })
                    .ok_or_else(ApiError::not_found)?;
                tx.table_mut::<Issues>().replace(issue)?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the issues: {e:?}"));
    server
}

fn succeed_head_of(server: &TestServer, number: i64) {
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let sha = tx
                .table::<Issues>()
                .by_number(PUBLIC, number)
                .and_then(|i| Some(i.pull.as_ref()?.head.sha.clone()))
                .ok_or_else(ApiError::not_found)?;
            let id = tx.next_id();
            tx.table_mut::<Statuses>().insert(Status {
                id,
                node_id: node_id::entity(node_id::STATUS, id),
                repo_id: PUBLIC,
                sha,
                state: StatusState::Success,
                context: "ci".into(),
                description: None,
                target_url: None,
                creator_id: fixture::ALICE_ID,
                created_at: Timestamp::SEED,
                updated_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the commit status: {e:?}"));
}

#[tokio::test]
async fn a_close_reason_finds_the_issues_closed_for_it() {
    // Given Write docs closed with no reason, an open issue, and issues closed as not planned,
    // closed as a duplicate, and reopened
    let server = server_with_close_reasons().await;

    for (reason, expected) in [
        ("completed", "Write docs"),
        ("not_planned", "Not planned"),
        ("%22not+planned%22", "Not planned"),
        ("duplicate", "Duplicate"),
        ("DUPLICATE", "Duplicate"),
        ("reopened", "Reopened"),
    ] {
        // When the issues are searched by each reason through REST and GraphQL
        let rest = rest_json(
            &server,
            &format!("q=repo:acme/public+is:issue+reason:{reason}"),
        )
        .await;
        let text = format!("repo:acme/public is:issue reason:{reason}")
            .replace("%22", "\"")
            .replace('+', " ");
        let graphql = titles(&server, fixture::ALICE_TOKEN, &text).await;

        // Then each finds only the issues of that reason, and completed also those closed with
        // no reason, as live octocat/Hello-World searches found 17 duplicate, 68 not_planned
        // and 3 reopened issues, each of only that reason, and a sample with 20 issues closed
        // with no reason and 10 completed found 30 for reason:completed
        assert_eq!(item_titles(&rest), [expected], "{reason}");
        assert_eq!(graphql, [expected], "{reason}");
    }

    let titles = async |query: &str| {
        let found = rest_json(&server, &format!("q=repo:acme/public+is:issue+{query}")).await;
        item_titles(&found)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let issues = titles("").await;
    let duplicate = titles("reason:duplicate").await;
    let completed = titles("reason:completed").await;
    let not_duplicate = titles("-reason:duplicate").await;
    let cases: &[(&str, &[String])] = &[
        ("reason:duplicate+reason:completed", &duplicate),
        ("reason:completed+reason:duplicate", &completed),
        ("reason:duplicate+-reason:duplicate", &duplicate),
        ("reason:duplicate+-reason:completed", &duplicate),
        ("reason:duplicate+reason:foo", &duplicate),
        ("reason:foo+reason:duplicate", &[]),
        ("-reason:duplicate+reason:foo", &[]),
        ("-reason:duplicate+-reason:not_planned", &not_duplicate),
        ("-reason:foo+-reason:duplicate", &issues),
    ];
    assert!(duplicate != completed && ![&duplicate, &not_duplicate].contains(&&issues));
    for (query, expected) in cases {
        // When repeated reasons run through REST
        let found = titles(query).await;

        // Then the first reason decides, also an unknown one, which finds nothing, and else the
        // first negated reason unless its value is unknown, as live octocat/Hello-World searches
        // found the 17 issues of reason:duplicate for reason:duplicate reason:completed,
        // reason:duplicate -reason:duplicate and reason:duplicate reason:foo, none for
        // reason:foo reason:duplicate, the 8772 of -reason:duplicate for -reason:duplicate
        // -reason:not_planned, and all 8789 issues for -reason:foo -reason:duplicate
        assert_eq!(found, *expected, "{query}");
    }
}

#[tokio::test]
async fn an_issue_status_finds_the_items_of_its_state_in_a_repository_of_an_organization() {
    // Given the open pull Proposal alpha, whose head alone has a successful commit status,
    // the draft Proposal beta, the merged pull Fix the parser, the closed pull Old proposal,
    // the open issue Parser crashes, Write docs closed with no reason, and issues closed as
    // not planned, closed as a duplicate, and reopened, in acme/public of the organization
    // acme
    let server = server_with_close_reasons().await;
    succeed_head_of(&server, 1);
    let titles = async |query: &str| {
        let found = rest_json(&server, &format!("q=repo:acme/public+{query}")).await;
        let mut titles: Vec<String> = item_titles(&found).into_iter().map(str::to_owned).collect();
        titles.sort_unstable();
        titles
    };
    let done = ["Fix the parser", "Old proposal", "Write docs"];
    let in_progress = ["Proposal alpha", "Proposal beta"];
    let pulls = [
        "Fix the parser",
        "Old proposal",
        "Proposal alpha",
        "Proposal beta",
    ];
    let open_issues = ["Parser crashes", "Reopened"];
    let all: Vec<&str> = [
        &done[..],
        &in_progress,
        &open_issues,
        &["Duplicate", "Not planned"],
    ]
    .concat();
    let but = |left: &[&str]| -> Vec<&str> {
        all.iter()
            .copied()
            .filter(|title| !left.contains(title))
            .collect()
    };
    let cases: &[(&str, Vec<&str>)] = &[
        ("status:done", done.to_vec()),
        ("status:Done", done.to_vec()),
        ("status:%22not+planned%22", vec!["Not planned"]),
        ("status:%22Not+Planned%22", vec!["Not planned"]),
        ("status:Duplicate", vec!["Duplicate"]),
        ("status:%22in+progress%22", in_progress.to_vec()),
        ("status:%22In+Progress%22", in_progress.to_vec()),
        ("status:backlog", Vec::new()),
        ("status:todo", Vec::new()),
        ("status:%22in+review%22", Vec::new()),
        ("status:IN_PROGRESS", Vec::new()),
        ("status:cancelled", Vec::new()),
        ("-status:done", but(&done)),
        ("-status:backlog", all.clone()),
        (
            "status:done+status:duplicate",
            [&done[..], &["Duplicate"]].concat(),
        ),
        ("status:backlog+status:done", done.to_vec()),
        ("status:done+-status:done", Vec::new()),
        (
            "-status:done+-status:%22not+planned%22",
            but(&[&done[..], &["Not planned"]].concat()),
        ),
        ("status:%22in+progress%22+status:pending", pulls.to_vec()),
        ("status:success", vec!["Proposal alpha"]),
        (
            "status:done+status:success",
            [&done[..], &["Proposal alpha"]].concat(),
        ),
        ("status:success+status:pending", pulls.to_vec()),
        ("-status:success+-status:pending", but(&pulls)),
        ("status:done+status:SUCCESS", done.to_vec()),
        ("status:error+status:done", done.to_vec()),
    ];
    for (query, expected) in cases {
        // When the items are searched by issue statuses through REST
        let mut expected = expected.clone();
        expected.sort_unstable();
        let found = titles(query).await;

        // Then Done finds closed pulls and the issues closed as completed, Not planned and
        // Duplicate the issues closed for them, and In progress open pulls, each in any case,
        // while Backlog, Todo, In review, in_progress and Cancelled, which only a stored status
        // gives, find nothing; a commit state finds the pulls whose head has it; the issue
        // statuses and commit states of a query find any of them, a commit state in another
        // case or one that no pull has adds nothing, and each negated one drops its items, as
        // live jquery/jquery searches, where every issue has the status null, found 5434 items
        // for status:done and status:Done as for is:closed reason:completed, 130 for
        // status:"not planned" and 2 for status:duplicate as for their reasons, 23 open pulls
        // for status:"In Progress", all but the 3 opened since mid-November 2026, which alone
        // status:"in review" found, none for status:backlog, status:todo, status:in_progress
        // and status:cancelled,
        // 5436 for status:done status:duplicate, 5434 for status:backlog status:done,
        // status:done status:SUCCESS and status:done status:error, 5444 for status:done
        // status:success, as for the 5434 of status:done and the 10 of status:success
        // -status:done, 198 for the 176 of status:success and the 22 of status:failure,
        // none for status:done -status:done, and the 100 left of 230 for -status:done
        // -status:"not planned"
        assert_eq!(found, expected, "{query}");
    }
}

#[tokio::test]
async fn a_negated_commit_state_drops_the_same_positive_one_but_a_negated_issue_status_does_not() {
    // Given Proposal alpha, whose head alone has a successful commit status, the pending pulls
    // Proposal beta, Fix the parser and Old proposal, Write docs closed with no reason, and
    // other issues in acme/public of the organization acme
    let server = server_with_close_reasons().await;
    succeed_head_of(&server, 1);
    let titles = async |query: &str| {
        let found = rest_json(&server, &format!("q=repo:acme/public+{query}")).await;
        let mut titles: Vec<String> = item_titles(&found).into_iter().map(str::to_owned).collect();
        titles.sort_unstable();
        titles
    };
    let (all, pending) = (titles("").await, titles("status:pending").await);
    let (not_pending, not_success) = (
        titles("-status:pending").await,
        titles("-status:success").await,
    );
    let success = titles("status:success").await;
    let cases: &[(&str, &[String])] = &[
        ("status:pending+-status:pending", &not_pending),
        ("-status:pending+status:pending", &not_pending),
        ("status:success+-status:success", &not_success),
        ("status:error+-status:error", &all),
        ("status:SUCCESS+-status:SUCCESS", &all),
        ("status:error+-status:ERROR", &[]),
        ("status:pending+-status:PENDING", &pending),
        ("status:pending+status:success+-status:pending", &success),
        (
            "status:pending+status:done+-status:pending",
            &["Write docs".to_owned()],
        ),
        ("status:%22in+progress%22+-status:%22in+progress%22", &[]),
        (
            "status:done+status:pending+-status:done",
            &["Proposal beta".to_owned()],
        ),
    ];
    assert!(![&all, &not_pending, &not_success].contains(&&pending));
    assert_eq!(success, ["Proposal alpha"]);
    for (query, expected) in cases {
        // When a status and its negation are searched through REST
        let found = titles(query).await;

        // Then a negated commit state drops each positive one of the same value in the same
        // case, as live jquery/jquery searches found the 2592 of -status:pending for
        // status:pending -status:pending in either order, the 5488 of -status:success for
        // status:success -status:success, all 5664 items for status:error -status:error and
        // status:SUCCESS -status:SUCCESS, none for status:error -status:ERROR, and the 3072
        // of status:pending for status:pending -status:PENDING; it still drops its items from
        // the other statuses, as they found the 176 of status:success for status:pending
        // status:success -status:pending and 2373 of the 5434 of status:done for
        // status:pending status:done -status:pending; and a negated issue status keeps its
        // positive one and drops its items, as they found none for status:"in progress"
        // -status:"in progress" and status:done -status:done, and 11 of the 3072 of
        // status:pending for status:done status:pending -status:done
        assert_eq!(found, *expected, "{query}");
    }
}

#[tokio::test]
async fn a_negated_issue_status_beside_dropped_commit_states_finds_nothing() {
    // Given Proposal alpha, open and alone with a successful commit status on its head, the
    // pending pulls, and issues closed for each reason in acme/public of the organization acme
    let server = server_with_close_reasons().await;
    succeed_head_of(&server, 1);
    let titles = async |query: &str| {
        let found = rest_json(&server, &format!("q=repo:acme/public+{query}")).await;
        let mut titles: Vec<String> = item_titles(&found).into_iter().map(str::to_owned).collect();
        titles.sort_unstable();
        titles
    };
    let (all, not_pending) = (titles("").await, titles("-status:pending").await);
    let neither = titles("-status:pending+-status:success").await;
    let success = titles("status:success").await;
    let cases: &[(&str, &[String])] = &[
        ("status:pending+-status:pending+-status:backlog", &[]),
        ("-status:backlog+status:pending+-status:pending", &[]),
        ("status:pending+-status:pending+-status:done", &[]),
        (
            "status:pending+-status:pending+-status:%22in+progress%22",
            &[],
        ),
        (
            "status:pending+-status:pending+-status:%22not+planned%22",
            &[],
        ),
        ("status:pending+-status:pending+-status:todo", &[]),
        ("status:error+-status:error+-status:done", &[]),
        ("status:SUCCESS+-status:SUCCESS+-status:backlog", &[]),
        ("status:pending+-status:pending+-status:success", &neither),
        ("-status:pending+-status:backlog", &not_pending),
        ("-status:backlog", &all),
        (
            "status:pending+status:success+-status:pending+-status:done",
            &success,
        ),
    ];
    assert!(!not_pending.is_empty() && neither != not_pending);
    assert_eq!(success, ["Proposal alpha"]);
    for (query, expected) in cases {
        // When positive commit states, negated ones and a negated issue status are searched
        // through REST
        let found = titles(query).await;

        // Then the search finds nothing once the negated commit states drop every positive one
        // and a negated issue status stands beside them, as live jquery/jquery searches found
        // none for status:pending -status:pending with -status:backlog in either order or with
        // -status:done, -status:"in progress", -status:"not planned" or -status:todo, and none
        // for status:error -status:error -status:done and status:SUCCESS -status:SUCCESS
        // -status:backlog; a negated commit state there does not, as they found 2416 for
        // status:pending -status:pending -status:success; without positive commit states the
        // negated issue status only drops its items, as they found the 2592 of -status:pending
        // for -status:pending -status:backlog and all 5664 for -status:backlog; and a positive
        // commit state left keeps its items, as they found 10 of the 176 of status:success for
        // status:pending status:success -status:pending -status:done
        assert_eq!(found, *expected, "{query}");
    }
}

#[tokio::test]
async fn a_negated_rest_qualifier_drops_the_same_positive_one_where_github_does() {
    // Given the items of acme/public: pulls by bob and alice with heads under prompts/ to
    // main and one fix-parser pull to develop, issues by carol and alice, the labels bug,
    // Bug and docs, no comment, no assignee, no milestone and no language
    let server = server().await;
    let titles = async |query: &str| {
        let found = rest_json(&server, &format!("q=repo:acme/public+{query}")).await;
        let mut titles: Vec<String> = item_titles(&found).into_iter().map(str::to_owned).collect();
        titles.sort_unstable();
        titles
    };
    let all = titles("").await;
    let not_bob = titles("-author:bob").await;
    let neither = titles("-author:bob+-author:alice").await;
    let not_alice = titles("-involves:alice").await;
    let not_bug = titles("-label:bug").await;
    let not_docs_or_bug = titles("-label:docs,bug").await;
    let not_prompts = titles("-head:prompts").await;
    let not_main = titles("-base:main").await;
    for set in [&not_bob, &neither, &not_alice, &not_bug, &not_docs_or_bug] {
        assert!(!set.is_empty() && *set != all);
    }
    assert!(!not_prompts.is_empty() && !not_main.is_empty());
    let cases: &[(&str, &[String])] = &[
        ("author:bob+-author:BOB", &not_bob),
        ("-author:bob+author:bob", &not_bob),
        (
            "author:bob+author:alice+-author:bob+-author:alice",
            &neither,
        ),
        ("involves:alice+-involves:alice", &not_alice),
        ("assignee:alice+-assignee:ALICE", &all),
        ("mentions:alice+-mentions:alice", &all),
        ("commenter:alice+-commenter:alice", &all),
        ("reviewed-by:alice+-reviewed-by:alice", &all),
        ("review-involves:alice+-review-involves:alice", &all),
        ("label:bug+-label:BUG", &not_bug),
        ("label:%22bug%22+-label:bug", &not_bug),
        ("label:bug+-label:docs,bug", &not_docs_or_bug),
        (
            "label:bug+label:docs+-label:bug+-label:docs",
            &not_docs_or_bug,
        ),
        ("head:prompts+-head:PROMPTS", &not_prompts),
        ("base:main+-base:MAIN", &not_main),
        ("language:java+-language:JAVA", &all),
        ("language:cpp+-language:c%2B%2B", &all),
        ("comments:%3E5+-comments:%3E5", &all),
        ("comments:%22%3E5%22+-comments:%3E5", &all),
        ("interactions:%3E5+-interactions:%3E5", &all),
        ("created:%3C2000-01-01+-created:%3C2000-01-01", &all),
        ("closed:%3C2000-01-01+-closed:%3C2000-01-01", &all),
        ("label:bug,docs+-label:bug,docs", &[]),
        ("label:bug,docs+-label:bug+-label:docs", &[]),
        ("language:java+-language:python", &[]),
        ("comments:%3E5+-comments:%3E%3D6", &[]),
        ("created:%3C2000-01-01+-created:%3C%3D1999-12-31", &[]),
        ("review-requested:alice+-review-requested:alice", &[]),
        (
            "user-review-requested:alice+-user-review-requested:alice",
            &[],
        ),
        (
            "team-review-requested-user:alice+-team-review-requested-user:alice",
            &[],
        ),
        ("milestone:v1+-milestone:v1", &[]),
    ];
    for (query, expected) in cases {
        // When a qualifier and its negation are searched through REST
        let found = titles(query).await;

        // Then the negation drops each positive qualifier of the same name and value and still
        // drops its items, as live jquery/jquery searches found all 2394 issues or 3270 pulls
        // for each such pair whose positive value finds none: author:, in any case and order,
        // also two of them, assignee:, mentions:, commenter:, involves:, reviewed-by:,
        // review-involves:, label: in any case or quoted, or beside a negated list or each of
        // two, head: and base: in any case, language: in any case or alias, and comments:,
        // reactions:, interactions:, created:, updated:, closed: and merged: with the same text;
        // and it keeps the positive one, as they found none for a label list beside its negated
        // list or values, language:java -language:python, comments:>100000 -comments:>=100001,
        // created:<2000-01-01 -created:<=1999-12-31, review-requested:,
        // user-review-requested:, team-review-requested-user: and milestone:
        assert_eq!(found, *expected, "{query}");
    }
}

#[tokio::test]
async fn an_anonymous_rest_search_ignores_a_team_qualifier() {
    // Given the items of acme/public, and acme with no team zzz
    let server = server().await;
    let titles = async |token: Option<&str>, query: &str| {
        let query = format!("q=repo:acme/public+{query}");
        let answer = rest(&server, token, &query, "application/vnd.github+json").await;
        assert_eq!(answer.status, StatusCode::OK, "{query}: {}", answer.json());
        let mut titles: Vec<String> = item_titles(&answer.json())
            .into_iter()
            .map(str::to_owned)
            .collect();
        titles.sort_unstable();
        titles
    };
    let all = titles(None, "").await;
    assert_ne!(all, Vec::<String>::new());

    for query in [
        "team:acme/zzz",
        "-team:acme/zzz",
        "team:zzz",
        "team-review-requested:acme/zzz",
        "-team-review-requested:acme/zzz",
    ] {
        // When an anonymous searcher and alice search by a team through REST
        let anonymous = titles(None, query).await;
        let alice = titles(Some(fixture::ALICE_TOKEN), query).await;

        // Then the anonymous search finds every item, as live jquery/jquery searches without a
        // token found all 2394 issues or 3270 pulls for team:jquery/zzz, -team:jquery/zzz,
        // team:zzz, team:jquery/core and team-review-requested: with those teams, negated or
        // not, while alice's finds what a team that no searcher can see gives
        assert_eq!(anonymous, all, "{query}");
        let expected = if query.starts_with('-') {
            &all
        } else {
            &Vec::new()
        };
        assert_eq!(alice, *expected, "{query}");
    }
}

#[tokio::test]
async fn an_issue_status_that_github_does_not_know_or_outside_an_organization_is_refused() {
    // Given acme/public of the organization acme, and erin/notes of the user erin
    let server = server().await;
    for query in [
        "repo:acme/public+status:canceled",
        "repo:acme/public+status:not_planned",
        "repo:acme/public+status:open",
        "repo:acme/public+status:completed",
        "repo:acme/public+status:in-progress",
        "repo:acme/public+status:in_review",
        "repo:acme/public+status:planned",
        "repo:acme/public+status:started",
        "repo:acme/public+status:%22to+do%22",
        "repo:acme/public+status:done,duplicate",
        "repo:acme/public+status:done+status:zzz",
        "repo:erin/notes+status:done",
        "repo:erin/notes+status:backlog",
        "repo:erin/notes+-status:done",
        "repo:erin/notes+status:done+status:success",
    ] {
        // When a status that GitHub does not know is searched, or a known one in a
        // repository of a user
        let answer = rest(
            &server,
            Some(fixture::ALICE_TOKEN),
            &format!("q={query}"),
            "application/vnd.github+json",
        )
        .await;

        // Then the query is refused, as live jquery/jquery searches refused status:canceled,
        // status:not_planned, status:open, status:completed, status:in-progress,
        // status:"To do", status:done,duplicate and status:done status:zzz, cli/cli searches
        // refused the planning status keys status:in_review, status:planned and
        // status:started, and searches of
        // user:octocat and octocat/Hello-World refused status:done, status:backlog,
        // -status:done and status:done status:success
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
    }
}

#[tokio::test]
async fn an_issue_status_is_refused_before_a_count_or_linked_qualifier() {
    // Given erin/notes of the user erin, and acme/public of the organization acme
    let server = server().await;
    let refusal = async |query: &str| {
        let answer = rest(
            &server,
            Some(fixture::ALICE_TOKEN),
            &format!("q={query}"),
            "application/vnd.github+json",
        )
        .await;
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        answer.json()
    };
    let outside = refusal("repo:erin/notes+status:done").await;
    let unknown = refusal("repo:acme/public+status:zzz").await;

    let mut found = Vec::new();
    for query in [
        "status:done+linked:zzz",
        "linked:zzz+status:done",
        "status:done+linked:pr+linked:issue",
        "linked:pr+linked:issue+status:done",
        "status:done+comments:%3Eabc",
        "comments:%3Eabc+status:done",
        "status:zzz+comments:%3Eabc",
    ] {
        // When an issue status is searched beside a count or linked: that GitHub refuses
        found.push(refusal(&format!("repo:erin/notes+{query}")).await);
    }
    let mut found_unknown = Vec::new();
    for query in ["status:zzz+comments:%3Eabc", "comments:%3Eabc+status:zzz"] {
        found_unknown.push(refusal(&format!("repo:acme/public+{query}")).await);
    }

    // Then the issue status error answers, as live torvalds/linux searches answered each
    // with the error of status:done alone, and jquery/jquery searches the error of an
    // unknown status, while a text of only operators still answers first
    assert_ne!(unknown, outside);
    assert_ne!(refusal("repo:erin/notes+linked:zzz").await, outside);
    assert_ne!(refusal("repo:erin/notes+comments:%3Eabc").await, outside);
    assert_ne!(refusal("repo:erin/notes+status:done+AND").await, outside);
    assert_eq!(found, vec![outside; 7]);
    assert_eq!(found_unknown, vec![unknown; 2]);
}

#[tokio::test]
async fn a_rest_search_with_several_errors_answers_the_one_that_github_answers_first() {
    // Given texts that each hold one error alone, and acme/public of the organization acme
    let server = server().await;
    let error = async |token: Option<&str>, query: &str| {
        let answer = rest(
            &server,
            token,
            &format!("q={query}"),
            "application/vnd.github+json",
        )
        .await;
        (answer.status, answer.json())
    };
    let alice = Some(fixture::ALICE_TOKEN);
    let long = ["word"; 52].join("+");
    let six = "a+AND+b+AND+c+AND+d+AND+e+AND+f+AND+g";
    let nobody = "author:zzzzzzqq-nouser-x";
    let repo = "repo:acme/public";
    let alone = [
        error(alice, &format!("{repo}+{long}")).await,
        error(alice, &format!("{repo}+{six}")).await,
        error(alice, &format!("{repo}+AND")).await,
        error(alice, &format!("{repo}+{nobody}")).await,
        error(alice, &format!("{repo}+status:zzz")).await,
        error(alice, "").await,
        error(None, &format!("{repo}+bug&search_type=semantic")).await,
        error(alice, &format!("{repo}+comments:%3Eabc")).await,
        error(alice, "repo:acme/zzzzzzqq+bug").await,
    ];
    let [
        long_error,
        six_error,
        only_operators,
        nobody_error,
        status_error,
        missing,
        semantic,
        count_error,
        scope_error,
    ] = alone.clone();

    let mut found = Vec::new();
    for (token, query) in [
        (alice, format!("{repo}+{six}+{long}")),
        (alice, format!("{repo}+linked:zzz+AND+OR+NOT+AND+OR+NOT")),
        (alice, format!("{repo}+{six}+status:zzz")),
        (alice, format!("{repo}+{six}+comments:%3Eabc")),
        (alice, format!("{repo}+{nobody}+{long}")),
        (alice, format!("{repo}+{nobody}+status:zzz")),
        (alice, format!("{repo}+{nobody}+created:zzz")),
        (alice, format!("{repo}+{nobody}+linked:zzz")),
        (alice, format!("repo:acme/zzzzzzqq+{nobody}")),
        (None, format!("{repo}+{six}&search_type=semantic")),
        (None, format!("{repo}+{long}&search_type=semantic")),
        (None, format!("{repo}+comments:%3Eabc&search_type=semantic")),
        (None, "&search_type=semantic".to_owned()),
        (alice, "repo:acme/zzzzzzqq+comments:%3Eabc".to_owned()),
        (alice, "repo:acme/zzzzzzqq+linked:zzz".to_owned()),
        (
            alice,
            "repo:acme/zzzzzzqq+linked:pr+linked:issue".to_owned(),
        ),
        (
            alice,
            "repo:acme/zzzzzzqq+bug&page=11&per_page=100".to_owned(),
        ),
    ] {
        // When the text holds more than one error
        found.push(error(token, &query).await);
    }

    // Then the error answers that live jquery/jquery and torvalds/linux searches answered
    // first: no text, then a semantic search without a sign-in, then only operators, then
    // the length, then more than five operators, then an issue status, then an unknown
    // listed user, then a count or date value, then an unknown repository, then a linked:
    // value
    for (at, (status, body)) in alone.iter().enumerate() {
        for (other_status, other_body) in &alone[at + 1..] {
            assert!(status != other_status || body != other_body, "{body}");
        }
    }
    assert_eq!(
        found,
        [
            long_error.clone(),
            only_operators,
            six_error.clone(),
            six_error,
            long_error,
            status_error,
            nobody_error.clone(),
            nobody_error.clone(),
            nobody_error,
            semantic.clone(),
            semantic.clone(),
            semantic,
            missing,
            count_error,
            scope_error.clone(),
            scope_error.clone(),
            scope_error,
        ]
    );
}

#[tokio::test]
async fn a_rest_search_answers_a_page_past_i64_max_before_every_error_but_no_text() {
    // Given a page whose offset passes i64::MAX, and texts that each hold one other error
    let server = server().await;
    let error = async |token: Option<&str>, query: &str| {
        let answer = rest(
            &server,
            token,
            &format!("q={query}"),
            "application/vnd.github+json",
        )
        .await;
        (answer.status, answer.json())
    };
    let alice = Some(fixture::ALICE_TOKEN);
    let repo = "repo:acme/public";
    let past = "page=9223372036854775808&per_page=1";
    let overflow = error(alice, &format!("{repo}+bug&{past}")).await;
    assert_eq!(overflow.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        overflow.1["documentation_url"],
        "https://docs.github.com/rest/guides/using-pagination-in-the-rest-api"
    );
    assert_eq!(overflow.1["status"], "422");
    assert!(overflow.1.get("errors").is_none(), "{}", overflow.1);

    let (mut alone, mut found) = (Vec::new(), Vec::new());
    for (token, query) in [
        (alice, String::new()),
        (None, format!("{repo}+linked:zzz&search_type=semantic")),
        (alice, format!("{repo}+linked:zzz+AND+OR+NOT+AND+OR+NOT")),
        (alice, format!("{repo}+{}", ["word"; 52].join("+"))),
        (
            alice,
            format!("{repo}+a+AND+b+AND+c+AND+d+AND+e+AND+f+AND+g"),
        ),
        (alice, format!("{repo}+status:zzz")),
        (alice, format!("{repo}+author:zzzzzzqq-nouser-x")),
        (alice, format!("{repo}+comments:%3Eabc")),
        (alice, "repo:acme/zzzzzzqq+bug".to_owned()),
        (alice, format!("{repo}+linked:zzz")),
        (alice, format!("{repo}+project:zzz")),
    ] {
        alone.push(error(token, &query).await);
        // When the request also asks for the page past i64::MAX
        found.push(error(token, &format!("{query}&{past}")).await);
    }

    // Then live jquery/jquery searches answered no text first, and the page for every other
    // error
    assert!(alone.iter().all(|error| *error != overflow));
    let mut expected = vec![alone[0].clone()];
    expected.resize(alone.len(), overflow);
    assert_eq!(found, expected);
}

#[tokio::test]
async fn a_rest_project_qualifier_is_refused_after_a_listed_user_and_before_a_repository() {
    // Given a project: in acme/public, an unknown author and an unknown repository
    let server = server().await;
    let error = async |query: &str| {
        let answer = rest(
            &server,
            Some(fixture::ALICE_TOKEN),
            &format!("q={query}"),
            "application/vnd.github+json",
        )
        .await;
        (answer.status, answer.json())
    };
    let nobody = "author:zzzzzzqq-nouser-x";
    let project = error("repo:acme/public+project:zzz").await;
    let listed = error(&format!("repo:acme/public+{nobody}")).await;
    let scope = error("repo:acme/zzzzzzqq+bug").await;
    assert_eq!(project.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        project.1["documentation_url"],
        "https://docs.github.com/v3/search/"
    );
    for (key, value) in [("code", "invalid"), ("field", "q"), ("resource", "Search")] {
        assert_eq!(project.1["errors"][0][key], value, "{key}");
    }
    assert!(project != listed && project != scope && listed != scope);

    let mut found = Vec::new();
    for query in [
        format!("repo:acme/public+{nobody}+project:zzz"),
        "repo:acme/zzzzzzqq+project:zzz".to_owned(),
        "repo:acme/public+project:zzz&page=11&per_page=100".to_owned(),
        "repo:acme/public+-project:".to_owned(),
    ] {
        // When the text holds a project: beside another error, or a negated empty one
        found.push(error(&query).await);
    }

    // Then live jquery/jquery searches answered the unknown listed user first, then the
    // project: before an unknown repository and the page limit, whatever its sign and value
    assert_eq!(found, [listed, project.clone(), project.clone(), project]);
}

#[tokio::test]
async fn rest_search_reads_repeated_visibility_lock_and_draft_qualifiers_as_github_does() {
    // Given the search records, where acme/public is public, no item is locked, and Proposal
    // beta is a draft, and the searches that each case must equal
    let server = server().await;
    let titles = async |query: &str| {
        let found = rest_json(&server, &format!("q=repo:acme/public+{query}")).await;
        item_titles(&found)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let all = titles("").await;
    let pulls = titles("is:pr").await;
    let issues = titles("is:issue").await;
    let drafts = titles("draft:true").await;
    let ready = titles("draft:false").await;
    let not_drafts = titles("-draft:true").await;
    let not_ready = titles("-draft:false").await;
    let cases: &[(&str, &[String])] = &[
        ("is:private+is:public", &all),
        ("is:public+is:private", &[]),
        ("-is:public", &all),
        ("is:locked+is:unlocked", &all),
        ("is:unlocked+is:locked", &[]),
        ("is:locked+is:public+is:unlocked", &all),
        ("-is:locked", &all),
        ("draft:true+draft:false", &pulls),
        ("draft:false+draft:true", &pulls),
        ("is:draft+draft:false", &drafts),
        ("draft:false+is:draft", &drafts),
        ("is:draft+-draft:true", &drafts),
        ("-draft:false+draft:false", &not_ready),
        ("draft:true+-draft:true", &not_drafts),
        ("draft:true+draft:false+-draft:true", &ready),
        ("-draft:true+-draft:false", &issues),
        ("-is:draft", &ready),
        ("-is:draft+is:draft", &ready),
        ("is:draft+-is:draft", &ready),
        ("draft:true+-is:draft", &ready),
        ("-is:draft+-draft:false", &ready),
    ];
    assert!(!drafts.is_empty() && !ready.is_empty() && !issues.is_empty());
    assert!(![&not_drafts, &not_ready, &pulls].contains(&&all));
    for (query, expected) in cases {
        // When the query runs through REST
        let found = titles(query).await;

        // Then the last is:public or is:private and the last is:locked or is:unlocked win and
        // their negations are ignored, -is:draft beats is:draft, which beats draft:, and
        // draft: values add up less the negated ones, which apply alone when no value is left,
        // as live searches of octocat/Hello-World gave
        assert_eq!(found, *expected, "{query}");
    }
}

#[tokio::test]
async fn rest_search_reads_repeated_and_bad_archived_qualifiers_as_github_does() {
    // Given the search records with erin's notes archived, and the searches of the archived
    // and of the live repository that each case must equal
    let server = server().await;
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let notes = tx
                .table::<Repos>()
                .get(NOTES)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            tx.table_mut::<Repos>().replace(Repo {
                archived: true,
                ..(*notes).clone()
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("archive erin's notes: {e:?}"));
    let titles = async |query: &str| {
        let found = rest_json(&server, &format!("q={query}")).await;
        item_titles(&found)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let archived = titles("repo:erin/notes").await;
    let live = titles("repo:acme/public").await;
    let cases: &[(&str, &[String])] = &[
        ("archived:false+archived:true", &live),
        ("archived:true+archived:false", &archived),
        ("-archived:true", &live),
        ("-archived:false", &archived),
        ("archived:false+-archived:false", &archived),
        ("-archived:false+archived:false", &archived),
        ("archived:true+-archived:true", &live),
        ("-archived:true+archived:true", &live),
        ("-archived:true+-archived:false", &live),
        ("-archived:false+-archived:true", &archived),
        ("archived:bogus", &live),
        ("-archived:bogus", &archived),
        ("archived:bogus+archived:true", &live),
        ("archived:true+archived:bogus", &archived),
        ("archived:false+archived:true+-archived:true", &live),
        ("archived:true+-archived:false+-archived:true", &archived),
        ("archived:false+is:archived", &live),
        ("is:archived+archived:false", &live),
        ("-is:archived+archived:true", &archived),
    ];
    assert!(!archived.is_empty() && !live.is_empty());
    for (query, expected) in cases {
        // When the archived and the live repository are searched through REST
        let found = titles(&format!("repo:acme/public+repo:erin/notes+{query}")).await;

        // Then a value other than true reads as false, the first negated archived: decides,
        // else the first archived:, and either one beats is:archived, as live searches of
        // octocat/Hello-World and the archived atom/atom gave
        assert_eq!(found, *expected, "{query}");
    }
}

#[tokio::test]
async fn rest_search_reads_a_language_by_its_linguist_name_or_alias_and_drops_an_unknown_one() {
    // Given the search records with acme/public in Vim Script and erin's notes in JavaScript,
    // and the searches of each repository and of both that each case must equal
    let server = server().await;
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            for (id, language) in [(PUBLIC, "Vim Script"), (NOTES, "JavaScript")] {
                let repo = tx
                    .table::<Repos>()
                    .get(id)
                    .cloned()
                    .ok_or_else(ApiError::not_found)?;
                tx.table_mut::<Repos>().replace(Repo {
                    language: Some(language.to_owned()),
                    ..(*repo).clone()
                })?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("set the languages: {e:?}"));
    let titles = async |query: &str| {
        let found = rest_json(
            &server,
            &format!("q=repo:acme/public+repo:erin/notes+{query}"),
        )
        .await;
        item_titles(&found)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let both = titles("").await;
    let public = titles("-repo:erin/notes").await;
    let notes = titles("-repo:acme/public").await;
    assert!(!public.is_empty() && !notes.is_empty());
    let cases: &[(&str, &[String])] = &[
        ("language:javascript", &notes),
        ("language:js", &notes),
        ("language:node", &notes),
        ("-language:js", &public),
        ("language:vim-script", &public),
        ("language:%22vim+script%22", &public),
        ("language:%22%20javascript%22", &both),
        ("language:%22javascript%20%22", &both),
        ("language:vimscript", &public),
        ("language:VIM", &public),
        ("language:py", &[]),
        ("language:rusthon", &[]),
        ("language:pypy", &both),
        ("language:pyde", &both),
        ("language:foobarbaz", &both),
        ("-language:foobarbaz", &both),
        ("language:js+language:vim", &both),
        ("language:java+language:javascript", &notes),
        ("language:java+language:python", &[]),
        ("language:java+language:foobarbaz", &[]),
        ("language:js+language:vim+-language:js", &public),
        ("-language:java+-language:js", &public),
        ("language:java,javascript", &[]),
        ("language:javascript,vim", &notes),
        ("language:foobarbaz,javascript", &both),
        ("-language:foobarbaz,javascript", &both),
        ("-language:javascript,vim", &public),
        ("language:,vim", &public),
        ("language:%22%22,vim", &public),
        ("-language:,javascript", &public),
        ("language:,", &both),
        ("-language:,", &both),
    ];
    for (query, expected) in cases {
        // When both repositories are searched through REST with language qualifiers
        let found = titles(query).await;

        // Then a Linguist name, with a dash or a space, or an alias picks the repository of
        // that language, and a value that names no language, such as an interpreter, an
        // extension or a name with a space before or after it, drops the qualifier, also when
        // negated. Two languages pick the
        // repositories of either, a negated one leaves out its repositories, and a list of
        // values reads only its first value that is not empty, as live searches of
        // jquery/jquery, vim/vim and psf/requests gave
        assert_eq!(found, *expected, "{query}");
    }
}

#[tokio::test]
async fn rest_search_reads_only_the_first_4000_repositories_of_its_scope() {
    // Given erin's notes and 4000 more public repositories of erin, with an issue about a comet
    // in the first and in the last of them, and the sixth of them archived
    let server = server().await;
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let notes = tx
                .table::<Repos>()
                .get(NOTES)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            let mut added = Vec::new();
            for n in 0..4000 {
                let id = tx.next_id();
                tx.table_mut::<Repos>().insert(Repo {
                    id,
                    node_id: node_id::entity(node_id::REPOSITORY, id),
                    name: format!("more-{n}"),
                    archived: n == 5,
                    ..(*notes).clone()
                })?;
                added.push(id);
            }
            assert!(added.iter().all(|&id| id > NOTES));
            for (age, (repo, title)) in (1..).zip([
                (added[0], "Comet in the first"),
                (added[3999], "Comet in the last"),
            ]) {
                let item = Item {
                    repo,
                    number: 1,
                    title,
                    body: "",
                    author: ERIN_ID,
                    closed: false,
                    labels: &[],
                    branches: None,
                    draft: false,
                    merged: false,
                };
                insert(tx, age, &item)?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the repositories: {e:?}"));

    // When erin's repositories are searched for comets through REST and GraphQL
    let rest = rest_json(&server, "q=user:erin+comet").await;
    let graphql = titles(&server, fixture::ALICE_TOKEN, "user:erin comet").await;
    let excluded = rest_json(&server, "q=user:erin+comet+-repo:erin/more-0").await;
    let unarchived = rest_json(&server, "q=user:erin+comet+archived:false").await;

    // Then REST reads the first 4000 repositories by ID that match the repository qualifiers,
    // as GitHub documents that it searches up to 4000 repositories that match the filters, and
    // GraphQL reads all of them
    assert_eq!(item_titles(&rest), ["Comet in the first"]);
    assert_eq!(graphql, ["Comet in the last", "Comet in the first"]);
    assert_eq!(item_titles(&excluded), ["Comet in the last"]);
    assert_eq!(
        item_titles(&unarchived),
        ["Comet in the last", "Comet in the first"]
    );
}

#[tokio::test]
async fn rest_search_refuses_bad_qualifier_values_as_github_does() {
    // Given the search records
    let server = server().await;

    for query in [
        "repo:acme/public+created:garbage",
        "repo:acme/public+-merged:garbage",
        "repo:acme/public+updated:>garbage",
        "repo:acme/public+created:2025-02-29",
        "repo:acme/public+created:2026-04-31",
        "repo:acme/public+created:2026-02-31T10:00:00",
        "repo:acme/public+created:2026-01-01T-1:00:00",
        "repo:acme/public+created:2026-01-01T00:-1:00",
        "repo:acme/public+created:2026-01-01t00:00:00",
        "repo:acme/public+created:2026-01-01T00:00:60",
        "repo:acme/public+created:2026-01-01T25:00:00",
        "repo:acme/public+created:2026-01-01%2B01:00",
        "repo:acme/public+created:..",
        "repo:acme/public+created:*..",
        "repo:acme/public+created:garbage..",
        "repo:acme/public+created:..2026",
        "repo:acme/public+created:2026-01..",
        "repo:acme/public+created:2025..2026..2027",
        "repo:acme/public+created:garbage..1969",
        "repo:acme/public+created:2026/01/01",
        "repo:acme/public+created:2026-01-01..x",
        "repo:acme/public+comments:1..0",
        "repo:acme/public+reactions:2..1",
        "repo:acme/public+created:2026-01-01T00.5Z",
        "repo:acme/public+created:2026-01-01T00:00.5z",
        "repo:acme/public+created:1969-12-31",
        "repo:acme/public+-created:1969-12-31",
        "repo:acme/public+created:>=2971-01-01",
        "repo:acme/public+created:9999",
        "repo:acme/public+created:1969-01-01..2026-01-01",
        "repo:acme/public+created:1969-12-31..",
        "repo:acme/public+created:1969-12-31T24:00:00",
        "repo:acme/public+status:zzz",
        "repo:acme/public+linked:zzz",
        "repo:acme/public+author:*",
        "repo:acme/nothing+-repo:acme/nothing",
        "repo:acme/nothing&page=1000",
    ] {
        // When a date is not a date or names a day that its month does not have, as live
        // created:2021-02-29 and created:2021-04-31 did, a time has a signed field, a lower
        // case t or an hour, minute or second out of range, or a day alone has a zone or
        // slashes, a date range has an empty end and no full day at the other (a year alone
        // may start it), the first ends of a range of three are no full days, a fraction
        // of one digit after the hour or minute ends in Z, a year is outside 1970 to 2970,
        // or a count range has its ends in the wrong order, as live searches of
        // octocat/Hello-World did, status: or linked: has a bad value, author: is *, or
        // the only named repository does not exist, also when a -repo: drops it or the page
        // is past the first thousand results
        let answer = rest(
            &server,
            Some(fixture::ALICE_TOKEN),
            &format!("q={query}"),
            "application/vnd.github+json",
        )
        .await;

        // Then GitHub's validation error names the query
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        let error = &answer.json()["errors"][0];
        assert_eq!(
            (&error["resource"], &error["field"], &error["code"]),
            (&json!("Search"), &json!("q"), &json!("invalid")),
            "{query}"
        );
    }
}

const TEXT_MATCH: &str = "application/vnd.github.text-match+json";

fn repositories_url(found: &Value) -> String {
    let repository = found["items"][0]["repository_url"]
        .as_str()
        .unwrap_or_default();
    let api = repository.trim_end_matches("/repos/acme/public");
    format!("{api}/repositories/{PUBLIC}")
}

#[tokio::test]
async fn a_text_match_search_names_the_matched_field() {
    // Given an issue titled Parser crashes
    let server = server().await;

    // When it is found by its title with the text-match media type
    let found = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        "q=parser+in:title+repo:acme/public+is:issue",
        TEXT_MATCH,
    )
    .await
    .json();

    // Then the match names its object, field, fragment and the place of the match in it
    assert_eq!(item_titles(&found), ["Parser crashes"]);
    let base = repositories_url(&found);
    assert_eq!(
        found["items"][0]["text_matches"],
        json!([{"object_url": format!("{base}/issues/4"), "object_type": "Issue",
                "property": "title", "fragment": "Parser crashes",
                "matches": [{"text": "Parser", "indices": [0, 6]}]}])
    );
}

#[tokio::test]
async fn only_a_github_media_type_with_the_text_match_param_adds_text_matches() {
    // Given an issue titled Parser crashes
    let server = server().await;
    for (accept, expected) in [
        (TEXT_MATCH, true),
        ("application/vnd.github.v3.text-match+json", true),
        (
            "application/vnd.github.text-match+json; charset=utf-8",
            true,
        ),
        ("application/vnd.github.text-match", true),
        (
            "application/json, application/vnd.github.text-match+json",
            true,
        ),
        ("application/json; x=text-match", false),
        ("application/vnd.github.text-matches+json", false),
        ("application/vnd.github+json", false),
        (
            "application/vnd.github+json, application/vnd.github.text-match+json",
            true,
        ),
        (
            "application/vnd.github.foo+json, application/vnd.github.text-match+json",
            true,
        ),
        (
            "application/vnd.github.text-match+json;q=0.1, application/vnd.github.foo+json",
            true,
        ),
        ("application/vnd.github.raw.text-match+json", true),
        ("application/vnd.github.text-match.foo+json", true),
        ("application/vnd.github.text-match.+json", true),
        ("application/vnd.github..text-match+json", false),
        ("*/*, application/vnd.github.text-match+json;q=0.5", false),
    ] {
        // When it is found by its title with each Accept header
        let found = rest(
            &server,
            Some(fixture::ALICE_TOKEN),
            "q=parser+in:title+repo:acme/public+is:issue",
            accept,
        )
        .await
        .json();

        // Then a text-match name among the names of the GitHub ranges adds the text matches,
        // as live searches on 2026-12-01 gave them for each of these forms but not for
        // application/json; x=text-match, the param text-matches, a text-match after an
        // empty name or a header whose first ranked range is */*
        assert_eq!(
            found["items"][0].get("text_matches").is_some(),
            expected,
            "{accept}"
        );
    }

    // When it is found with application/json and the text-match type in two Accept fields
    let mut fields = HeaderMap::new();
    fields.append(header::ACCEPT, HeaderValue::from_static("application/json"));
    fields.append(header::ACCEPT, HeaderValue::from_static(TEXT_MATCH));
    let found = GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .call_headers(
            Method::GET,
            "search/issues?q=parser+in:title+repo:acme/public+is:issue",
            fields,
        )
        .await
        .json();

    // Then the fields read as one header and add the text matches, as a live search with
    // these two fields did on 2026-12-01
    assert!(found["items"][0].get("text_matches").is_some());
}

#[tokio::test]
async fn a_text_match_highlights_a_commit_sha_in_the_text() {
    // Given an issue whose body names commit 7fd1a60
    let server = server().await;
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let item = Item {
                repo: PUBLIC,
                number: 7,
                title: "Release notes",
                body: "Fixed in 7fd1a60 on main",
                author: fixture::ALICE_ID,
                closed: false,
                labels: &[],
                branches: None,
                draft: false,
                merged: false,
            };
            insert(tx, 7, &item)
        })
        .unwrap_or_else(|e| panic!("seed the issue: {e:?}"));

    // When 7fd1a60 is searched with the text-match media type
    let found = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        "q=7fd1a60+repo:acme/public",
        TEXT_MATCH,
    )
    .await
    .json();

    // Then the body match highlights the SHA as a word, as live text matches of 7fd1a60 in
    // octocat/Hello-World bodies do
    assert_eq!(item_titles(&found), ["Release notes"]);
    let base = repositories_url(&found);
    assert_eq!(
        found["items"][0]["text_matches"],
        json!([{"object_url": format!("{base}/issues/7"), "object_type": "Issue",
                "property": "body", "fragment": "Fixed in 7fd1a60 on main\n",
                "matches": [{"text": "7fd1a60", "indices": [9, 16]}]}])
    );
}

#[tokio::test]
async fn a_text_match_cut_waits_for_a_phrase_only_after_the_last_single_term_of_its_word() {
    // Given an issue whose body holds best practices where the first fragment ends
    let server = server().await;
    let body = format!(
        "{}best practices {}",
        "word ".repeat(37),
        "tail ".repeat(40)
    )
    .leak();
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let item = Item {
                repo: PUBLIC,
                number: 7,
                title: "Release notes",
                body,
                author: fixture::ALICE_ID,
                closed: false,
                labels: &[],
                branches: None,
                draft: false,
                merged: false,
            };
            insert(tx, 7, &item)
        })
        .unwrap_or_else(|e| panic!("seed the issue: {e:?}"));
    let last_word = async |query: &str| {
        let found = rest(
            &server,
            Some(fixture::ALICE_TOKEN),
            &format!("q={query}+repo:acme/public"),
            TEXT_MATCH,
        )
        .await
        .json();
        found["items"][0]["text_matches"][0]["fragment"]
            .as_str()
            .and_then(|fragment| fragment.split_whitespace().last())
            .map(str::to_owned)
    };

    // When the phrase is searched alone, before the word practices or after it
    let alone = last_word("%22best+practices%22").await;
    let before = last_word("%22best+practices%22+practices").await;
    let after = last_word("practices+%22best+practices%22").await;

    // Then a word after the phrase lets the cut through, as live cli/cli 14780 gave a fragment
    // that ends at gh for "lines none" and none "lines none", but at none for
    // "lines none" none
    assert_eq!(alone.as_deref(), Some("tail"));
    assert_eq!(before.as_deref(), Some("practices"));
    assert_eq!(after.as_deref(), Some("tail"));

    let (short, long) = (["best", "practices", "tail"], ["practices", "tail", "tail"]);
    for (query, expected) in [
        (
            "%22best+practices%22+practices+%22best+practices+tail%22+%22best+practices%22",
            long,
        ),
        (
            "%22best+practices%22+%22best+practices+tail%22+%22best+practices%22",
            short,
        ),
        ("%22best+practices%22+%22best+practices+tail%22", short),
        ("%22best+practices+tail%22+%22best+practices%22", long),
        (
            "%22best+practices%22+practices+%22best+practices+tail%22",
            long,
        ),
        (
            "practices+%22best+practices+tail%22+%22best+practices%22",
            long,
        ),
    ] {
        // When two phrases start at best, with a word practices before or between them
        let found = rest(
            &server,
            Some(fixture::ALICE_TOKEN),
            &format!("q={query}+repo:acme/public"),
            TEXT_MATCH,
        )
        .await
        .json();
        let fragment = found["items"][0]["text_matches"][0]["fragment"]
            .as_str()
            .unwrap_or_default();
        let words: Vec<&str> = fragment.split_whitespace().collect();

        // Then the first phrase clause after the last word practices holds the cut, as live
        // cli/cli 14780 ended at gh issue for "lines none" none "lines none gh" "lines none",
        // "lines none gh" "lines none", "lines none" none "lines none gh" and
        // none "lines none gh" "lines none", but at gh for "lines none" "lines none gh" and
        // "lines none" "lines none gh" "lines none"
        assert_eq!(words[words.len().saturating_sub(3)..], expected, "{query}");
    }
}

fn comment_on(tx: &mut TxMut<'_>, number: i64, body: &str, at: Timestamp) -> Result<i64, ApiError> {
    let issue_id = tx
        .table::<Issues>()
        .by_number(PUBLIC, number)
        .map(|i| i.id)
        .ok_or_else(ApiError::not_found)?;
    let id = tx.next_id();
    tx.table_mut::<IssueComments>().insert(IssueComment {
        id,
        node_id: node_id::entity(node_id::ISSUE_COMMENT, id),
        repo_id: PUBLIC,
        issue_id,
        user_id: fixture::BOB_ID,
        body: body.into(),
        via_app_id: None,
        created_at: at,
        updated_at: at,
        last_edited_at: None,
    })?;
    Ok(id)
}

fn review_on(
    tx: &mut TxMut<'_>,
    number: i64,
    (state, body): (ReviewState, &str),
    at: Timestamp,
) -> Result<(), ApiError> {
    review_by(tx, number, fixture::BOB_ID, (state, body), at)
}

fn review_by(
    tx: &mut TxMut<'_>,
    number: i64,
    user_id: i64,
    (state, body): (ReviewState, &str),
    at: Timestamp,
) -> Result<(), ApiError> {
    let issue_id = tx
        .table::<Issues>()
        .by_number(PUBLIC, number)
        .map(|i| i.id)
        .ok_or_else(ApiError::not_found)?;
    let id = tx.next_id();
    tx.table_mut::<Reviews>().insert(Review {
        id,
        node_id: node_id::entity(node_id::REVIEW, id),
        repo_id: PUBLIC,
        issue_id,
        user_id,
        state,
        body: body.into(),
        commit_id: None,
        submitted_at: (state != ReviewState::Pending).then_some(at),
        created_at: at,
        last_edited_at: None,
    })?;
    Ok(())
}

#[tokio::test]
async fn a_text_match_gives_the_first_matching_comment_before_the_title_and_the_body() {
    // Given an issue about a quokka in its title and body, with a comment that does not name
    // it, then two comments that do, the second of them with every query word
    let server = server().await;
    let second = server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let item = Item {
                repo: PUBLIC,
                number: 7,
                title: "Quokka sighting",
                body: "A quokka near the lake",
                author: fixture::ALICE_ID,
                closed: false,
                labels: &[],
                branches: None,
                draft: false,
                merged: false,
            };
            insert(tx, 7, &item)?;
            comment_on(tx, 7, "Lovely photo", Timestamp::SEED)?;
            let second = comment_on(tx, 7, "Another quokka here", Timestamp::SEED)?;
            comment_on(tx, 7, "The quokka at the lake", Timestamp::SEED)?;
            Ok(second)
        })
        .unwrap_or_else(|e| panic!("seed the issue: {e:?}"));

    // When the issue is searched for a quokka at the lake with the text-match media type
    let found = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        "q=quokka+lake+repo:acme/public",
        TEXT_MATCH,
    )
    .await
    .json();

    // Then the matches hold one comment, the first that holds a query word, ahead of the title
    // and the body, as live searches show: each of ten rust-lang/rust items with 37 to 128
    // comments had one comment match first, and in octocat/Hello-World issue 42 a search for
    // hello archaeology matched the first comment with hello, not a later one with both
    let base = repositories_url(&found);
    assert_eq!(
        found["items"][0]["text_matches"],
        json!([{"object_url": format!("{base}/issues/comments/{second}"),
                "object_type": "IssueComment", "property": "body",
                "fragment": "Another quokka here\n",
                "matches": [{"text": "quokka", "indices": [8, 14]}]},
               {"object_url": format!("{base}/issues/7"), "object_type": "Issue",
                "property": "title", "fragment": "Quokka sighting",
                "matches": [{"text": "Quokka", "indices": [0, 6]}]},
               {"object_url": format!("{base}/issues/7"), "object_type": "Issue",
                "property": "body", "fragment": "A quokka near the lake\n",
                "matches": [{"text": "quokka", "indices": [2, 8]},
                            {"text": "lake", "indices": [18, 22]}]}])
    );
}

#[tokio::test]
async fn a_text_match_of_a_comment_and_one_other_field_gives_the_comment_last() {
    // Given an issue about a wallaby in its title and a comment, and one about a wallaby in its
    // body and a comment
    let server = server().await;
    let (titled, bodied) = server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let item = |number, title, body| Item {
                repo: PUBLIC,
                number,
                title,
                body,
                author: fixture::ALICE_ID,
                closed: false,
                labels: &[],
                branches: None,
                draft: false,
                merged: false,
            };
            insert(tx, 7, &item(7, "Wallaby sighting", ""))?;
            insert(tx, 8, &item(8, "Sighting", "A wallaby"))?;
            let titled = comment_on(tx, 7, "One wallaby", Timestamp::SEED)?;
            let bodied = comment_on(tx, 8, "Two wallaby", Timestamp::SEED)?;
            Ok((titled, bodied))
        })
        .unwrap_or_else(|e| panic!("seed the issues: {e:?}"));

    // When the issues are searched for a wallaby with the text-match media type
    let found = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        "q=wallaby+repo:acme/public&sort=created&order=asc",
        TEXT_MATCH,
    )
    .await
    .json();

    // Then the title or the body comes before the comment, as in all 272 live
    // octocat/Hello-World readme results with two fields matched, where a comment came first in
    // all 24 results with the title and the body also matched
    let base = repositories_url(&found);
    let comment = |id: i64, fragment: &str| {
        json!({"object_url": format!("{base}/issues/comments/{id}"),
               "object_type": "IssueComment", "property": "body",
               "fragment": format!("{fragment}\n"),
               "matches": [{"text": "wallaby", "indices": [4, 11]}]})
    };
    assert_eq!(
        found["items"][0]["text_matches"],
        json!([{"object_url": format!("{base}/issues/7"), "object_type": "Issue",
                "property": "title", "fragment": "Wallaby sighting",
                "matches": [{"text": "Wallaby", "indices": [0, 7]}]},
               comment(titled, "One wallaby")])
    );
    assert_eq!(
        found["items"][1]["text_matches"],
        json!([{"object_url": format!("{base}/issues/8"), "object_type": "Issue",
                "property": "body", "fragment": "A wallaby\n",
                "matches": [{"text": "wallaby", "indices": [2, 9]}]},
               comment(bodied, "Two wallaby")])
    );
}

#[tokio::test]
async fn a_search_in_comments_reads_submitted_review_bodies_after_issue_comments() {
    // Given a review body about a wombat on Fix the parser, an earlier review body and a later
    // issue comment about a wombat on Proposal alpha, and a pending review about a wombat on
    // Proposal beta
    let server = server().await;
    let later = Timestamp::SEED.plus_seconds(60);
    let comment = server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            review_on(
                tx,
                3,
                (ReviewState::Commented, "The wombat test passes now"),
                Timestamp::SEED,
            )?;
            review_on(
                tx,
                1,
                (ReviewState::Approved, "A wombat approves"),
                Timestamp::SEED,
            )?;
            let comment = comment_on(tx, 1, "One more wombat", later)?;
            review_on(
                tx,
                2,
                (ReviewState::Pending, "wombat draft"),
                Timestamp::SEED,
            )?;
            Ok(comment)
        })
        .unwrap_or_else(|e| panic!("seed the reviews: {e:?}"));

    // When comments are searched for a wombat through GraphQL, and through REST with the
    // text-match media type
    let mut titles = titles(
        &server,
        fixture::ALICE_TOKEN,
        "repo:acme/public wombat in:comments",
    )
    .await;
    titles.sort();
    let found = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        "q=wombat+in:comments+repo:acme/public",
        TEXT_MATCH,
    )
    .await
    .json();

    // Then both find the two pull requests with a submitted review body or comment, a review
    // body matches with no object type and the API root as its URL, and an issue comment comes
    // before an earlier review body, as live sharkdp/bat searches show
    assert_eq!(titles, ["Fix the parser", "Proposal alpha"]);
    let base = repositories_url(&found);
    let api = base.trim_end_matches(&format!("/repositories/{PUBLIC}"));
    let mut matches: Vec<(Value, Value)> = found["items"]
        .as_array()
        .unwrap_or_else(|| panic!("no items in {found}"))
        .iter()
        .map(|i| (i["title"].clone(), i["text_matches"].clone()))
        .collect();
    matches.sort_by_key(|(title, _)| title.to_string());
    assert_eq!(
        matches,
        [
            (
                json!("Fix the parser"),
                json!([{"object_url": api, "object_type": null, "property": "body",
                        "fragment": "The wombat test passes now\n",
                        "matches": [{"text": "wombat", "indices": [4, 10]}]}])
            ),
            (
                json!("Proposal alpha"),
                json!([{"object_url": format!("{base}/issues/comments/{comment}"),
                        "object_type": "IssueComment", "property": "body",
                        "fragment": "One more wombat\n",
                        "matches": [{"text": "wombat", "indices": [9, 15]}]}])
            ),
        ]
    );
}

#[tokio::test]
async fn rest_search_leaves_out_empty_groups_and_finds_nothing_for_only_empty_groups() {
    // Given the search records, the issues that parser finds, and the more issues that parser
    // OR proposal finds
    let server = server().await;
    let titles_of = async |text: &str| -> Vec<String> {
        let found = rest_json(&server, &format!("q=repo:acme/public+{text}")).await;
        item_titles(&found).into_iter().map(str::to_owned).collect()
    };
    let parser = titles_of("parser").await;
    let either = titles_of("parser+OR+proposal").await;
    assert_ne!(parser.len(), 0);
    assert!(either.len() > parser.len());
    let (none, parser, either): (&[String], &[String], &[String]) = (&[], &parser, &either);
    for (text, expected) in [
        ("()", none),
        ("NOT+()", none),
        ("()+()", none),
        ("()+parser", parser),
        ("parser+()", parser),
        ("()+OR+parser", parser),
        ("NOT+()+parser", parser),
        ("parser+(()+OR+())", parser),
        ("parser+()+OR+proposal", either),
        ("parser+AND+()+OR+proposal", either),
        ("parser+NOT+()+OR+proposal", either),
        ("proposal+OR+()+parser", parser),
        ("proposal+OR+%22%22+parser", parser),
        ("()+OR+proposal+parser", parser),
        ("parser+proposal+OR+()", parser),
        ("(proposal+OR+())+parser", parser),
        ("parser+(proposal+OR+%22%22)", parser),
        ("proposal+OR+()+OR+parser", either),
        ("proposal+OR+()+parser+OR+()", either),
        ("proposal+OR+(parser+OR+())", either),
    ] {
        // When the text is searched
        let found = titles_of(text).await;

        // Then an empty group or empty quoted text drops out, also after NOT, an OR next to it
        // still makes the word on its other side one that finds nothing more beside a word
        // without OR, and a text of only empty groups finds nothing, as live
        // octocat/Hello-World searches of these texts with must and readme show: on
        // 2026-12-01 must OR () readme, must OR "" readme, () OR must readme,
        // readme must OR (), (must OR ()) readme and readme (must OR "") found the 919 of
        // readme, and must OR () OR readme, must OR () readme OR () and
        // must OR (readme OR ()) the 927 of must OR readme
        assert_eq!(found, expected, "{text}");
    }
}

#[tokio::test]
async fn a_word_of_only_punctuation_drops_out_without_taking_an_operator_from_the_words() {
    // Given the search records, and what parser and parser crashes find through REST and
    // GraphQL in every repository that the actor can read, where a qualifier of GraphQL would
    // join the operators
    let server = server().await;
    let both = async |text: &str| {
        let query = text.replace(' ', "+").replace('"', "%22");
        let found = rest_json(&server, &format!("q={query}")).await;
        let rest: Vec<String> = item_titles(&found).into_iter().map(str::to_owned).collect();
        (rest, titles(&server, fixture::ALICE_TOKEN, text).await)
    };
    let parser = both("parser").await;
    let crashes = both("parser crashes").await;
    assert_ne!(parser.0.len(), 0);
    assert_ne!(crashes, both("parser NOT crashes").await);
    let public = both("repo:acme/public").await;
    assert_ne!(public.0.len(), 0);
    let none = (Vec::new(), Vec::new());
    for (text, expected) in [
        ("repo:acme/public ---", &none),
        ("repo:acme/public \"---\"", &none),
        ("repo:acme/public NOT \"---\"", &none),
        ("repo:acme/public \"\"", &public),
        ("parser ---", &parser),
        ("--- parser", &parser),
        ("parser OR ---", &parser),
        ("--- OR parser", &parser),
        ("parser NOT ---", &parser),
        ("NOT --- parser", &parser),
        ("parser \"---\"", &parser),
        ("\"---\" parser", &parser),
        ("\"---\" OR parser", &parser),
        ("parser NOT --- crashes", &crashes),
        ("parser NOT \"---\" crashes", &crashes),
    ] {
        // When the text is searched through REST and GraphQL
        let found = both(text).await;

        // Then the word of only punctuation drops out, and a NOT before it does not reach the
        // next word, but a text left with no other word finds nothing, unlike an empty quoted
        // text, as live octocat/Hello-World searches on 2026-12-01 show: must ---, --- must,
        // must OR ---, --- OR must, must NOT ---, NOT --- must, must "---", "---" must and
        // "---" OR must found the 20 of must, must NOT --- readme and must NOT "---" readme
        // the 12 of must readme where must NOT readme found 8, ---, "---" and NOT "---" found
        // nothing, and "" the 10916 of the repository
        assert_eq!(&found, expected, "{text}");
    }
}

#[tokio::test]
async fn a_word_split_by_a_hyphen_needs_its_parts_in_one_field_and_an_underscore_joins_one_token() {
    // Given an issue with mux and empty far apart in its body, one with empty in its title and
    // mux in its body, one titled with GH_TOKEN, and one with gh and token apart in its title
    let server = server().await;
    let far = format!("mux {}empty", "word ".repeat(20)).leak();
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let item = |number, title, body| Item {
                repo: PUBLIC,
                number,
                title,
                body,
                author: fixture::ALICE_ID,
                closed: false,
                labels: &[],
                branches: None,
                draft: false,
                merged: false,
            };
            insert(tx, 7, &item(7, "Release notes", far))?;
            insert(tx, 8, &item(8, "Empty pane", "The mux"))?;
            insert(tx, 9, &item(9, "Read GH_TOKEN first", ""))?;
            insert(tx, 10, &item(10, "gh needs a token", ""))
        })
        .unwrap_or_else(|e| panic!("seed the issues: {e:?}"));
    let both = async |text: &str| {
        let text = format!("repo:acme/public {text}");
        let query = text.replace(' ', "+").replace('"', "%22");
        let found = rest_json(&server, &format!("q={query}")).await;
        let mut rest: Vec<String> = item_titles(&found).into_iter().map(str::to_owned).collect();
        let mut graphql = titles(&server, fixture::ALICE_TOKEN, &text).await;
        rest.sort();
        graphql.sort();
        (rest, graphql)
    };
    let (far, apart, joined, spaced) = (
        "Release notes",
        "Empty pane",
        "Read GH_TOKEN first",
        "gh needs a token",
    );
    for (text, expected) in [
        ("empty-mux", &[far][..]),
        ("mux-empty", &[far]),
        ("empty/mux", &[far]),
        ("empty,mux", &[far]),
        ("empty mux", &[apart, far]),
        ("\"empty mux\"", &[]),
        ("gh_token", &[joined]),
        ("\"gh_token\"", &[joined]),
        ("token", &[joined, spaced]),
        ("\"gh token\"", &[joined, spaced]),
        ("gh_token NOT token", &[]),
        ("token NOT gh_token", &[spaced]),
        ("token_first", &[]),
    ] {
        // When the text is searched through REST and GraphQL
        let (rest, graphql) = both(text).await;

        // Then a word split by a hyphen, a slash or a comma needs all its parts in one field
        // in any order, and a word joined by an underscore finds only the whole token, beside
        // its parts, as live cli/cli searches on 2026-12-01 show: empty-mux, mux-empty,
        // empty/mux and empty,mux found 5 without 14780, which holds empty in its title and
        // mux in its body, where empty mux found 6 and "empty mux" 3, gh_token and "gh_token"
        // found 248, and gh_token NOT token, gh_token NOT "gh token" and lines_none nothing,
        // where lines and none are common
        assert_eq!(rest, expected, "{text}");
        assert_eq!(graphql, expected, "{text}");
    }

    let matches = async |text: &str, title: &str| {
        let found = rest(
            &server,
            Some(fixture::ALICE_TOKEN),
            &format!("q=repo:acme/public+{text}"),
            TEXT_MATCH,
        )
        .await
        .json();
        found["items"]
            .as_array()
            .and_then(|items| items.iter().find(|i| i["title"] == title))
            .map(|item| item["text_matches"][0]["matches"].clone())
    };

    // When the words are searched with the text-match media type
    let whole = matches("gh_token", joined).await;
    let part = matches("token", joined).await;
    let parts = matches("empty-mux", far).await;

    // Then a whole token lights whole, a part lights alone, and each part of a split word
    // lights wherever it stands, as live cli/cli matches lit GH_TOKEN for gh_token, TOKEN of
    // GITHUB_TOKEN for token, and mux and empty far apart for empty-mux
    assert_eq!(
        whole,
        Some(json!([{"text": "GH_TOKEN", "indices": [5, 13]}]))
    );
    assert_eq!(part, Some(json!([{"text": "TOKEN", "indices": [8, 13]}])));
    assert_eq!(
        parts,
        Some(json!([{"text": "mux", "indices": [0, 3]}, {"text": "empty", "indices": [104, 109]}]))
    );
}

#[tokio::test]
async fn a_curly_apostrophe_reads_as_a_straight_one_that_joins_a_title_word_but_splits_a_body_word()
{
    // Given an issue with doesn't in its title, one with doesn’t in its body, and one with
    // doesn't in its body
    let server = server().await;
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let item = |number, title, body| Item {
                repo: PUBLIC,
                number,
                title,
                body,
                author: fixture::ALICE_ID,
                closed: false,
                labels: &[],
                branches: None,
                draft: false,
                merged: false,
            };
            insert(tx, 7, &item(7, "It doesn't close", ""))?;
            insert(tx, 8, &item(8, "Curly pane", "It doesn’t close"))?;
            insert(tx, 9, &item(9, "Straight pane", "It doesn't stop"))
        })
        .unwrap_or_else(|e| panic!("seed the issues: {e:?}"));
    let (title, curly) = ("It doesn't close", "Curly pane");
    for (text, expected) in [
        ("doesn't in:body", [curly]),
        ("doesn’t in:body", [curly]),
        ("doesn‘t in:body", [curly]),
        ("doesn't in:title", [title]),
        ("doesn’t in:title", [title]),
        ("doesn‘t in:title", [title]),
    ] {
        // When the text is searched through REST and GraphQL
        let text = format!("repo:acme/public {text}");
        let query = text
            .replace(' ', "+")
            .replace('\'', "%27")
            .replace('’', "%E2%80%99")
            .replace('‘', "%E2%80%98");
        let found = rest_json(&server, &format!("q={query}")).await;
        let graphql = titles(&server, fixture::ALICE_TOKEN, &text).await;

        // Then ‘, ’ and ' are one character, and a body reads ' as a break, as live cli/cli
        // searches on 2026-12-01 show: doesn't, doesn’t and doesn‘t each found the same 13
        // bodies, all with doesn’t, and the same 138 titles, with doesn't
        assert_eq!(item_titles(&found), expected, "{text}");
        assert_eq!(graphql, expected, "{text}");
    }

    // When doesn't is searched in bodies with the text-match media type
    let found = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        "q=repo:acme/public+doesn%27t+in:body",
        TEXT_MATCH,
    )
    .await
    .json();

    // Then the curly word lights whole, as each of the 13 live matches lit doesn’t
    assert_eq!(
        found["items"][0]["text_matches"][0]["matches"],
        json!([{"text": "doesn’t", "indices": [3, 10]}])
    );
}

#[tokio::test]
async fn an_issue_number_in_the_text_finds_its_issue_whatever_the_other_words_are() {
    // Given the closed issue 14780 and the open issues 14781 and 14782, whose texts hold no
    // number
    let server = server().await;
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let item = |number, title, closed| Item {
                repo: PUBLIC,
                number,
                title,
                body: "",
                author: fixture::ALICE_ID,
                closed,
                labels: &[],
                branches: None,
                draft: false,
                merged: false,
            };
            insert(tx, 7, &item(14780, "Release notes", true))?;
            insert(tx, 8, &item(14781, "Empty pane", false))?;
            insert(tx, 9, &item(14782, "Pane resize", false))
        })
        .unwrap_or_else(|e| panic!("seed the issues: {e:?}"));
    let found = async |text: &str| {
        let text = format!("repo:acme/public {text}");
        let query = text
            .replace('#', "%23")
            .replace('+', "%2B")
            .replace(' ', "+")
            .replace('"', "%22")
            .replace('\t', "%09")
            .replace('\n', "%0A")
            .replace('\x0b', "%0B")
            .replace('\x0c', "%0C")
            .replace('\r', "%0D")
            .replace('\u{a0}', "%C2%A0");
        let rest = rest_json(&server, &format!("q={query}")).await;
        let rest: Vec<String> = item_titles(&rest).into_iter().map(str::to_owned).collect();
        let graphql = titles(&server, fixture::ALICE_TOKEN, &text).await;
        (rest, graphql)
    };
    let (closed, open) = ("Release notes", "Empty pane");
    for (text, expected) in [
        ("14780", &[closed][..]),
        ("#14780", &[closed]),
        ("\"14780\"", &[closed]),
        ("14780 zzzzqqq", &[closed]),
        ("NOT 14780 zzzzqqq", &[closed]),
        ("\"zzzzqqq 14780\"", &[closed]),
        ("14780 -in:title", &[closed]),
        ("14780 14781", &[open, closed]),
        ("14780 OR 14781", &[open, closed]),
        ("14781 OR 14780", &[open, closed]),
        ("14780 in:title", &[]),
        ("14780 in:body", &[]),
        ("14780 in:xyz", &[]),
        ("14780 is:open", &[]),
        ("x.14780", &[]),
        ("x_14780", &[]),
        ("014780", &[]),
        ("14780-14781", &[]),
        ("( 14780 )", &[closed]),
        ("(14780)", &[]),
        ("14780)", &[]),
        ("(14780", &[]),
        ("(#14780)", &[]),
        ("-14780 zzzzqqq", &[]),
        ("+14780", &[]),
        ("14780,", &[]),
        ("\"14780", &[closed]),
        ("14780\"", &[closed]),
        ("\"\"14780\"\"", &[]),
        ("14780\"\"", &[]),
        ("\"\"14780", &[]),
        ("zzzzqqq 14780\"\"", &[]),
        ("14780\tzzzzqqq", &[closed]),
        ("14780\nzzzzqqq", &[closed]),
        ("14780\x0bzzzzqqq", &[closed]),
        ("14780\x0czzzzqqq", &[closed]),
        ("14780\rzzzzqqq", &[closed]),
        ("14780\u{a0}zzzzqqq", &[]),
    ] {
        // When the text is searched through REST and GraphQL
        let (mut rest, mut graphql) = found(text).await;
        rest.sort();
        graphql.sort();

        // Then each whole word of digits between ASCII spaces, tabs or line ends, also after #
        // or with one quote at an end, finds the issue of that number beside what the words
        // find, unless an in: value or a qualifier leaves it out, as live cli/cli searches on
        // 2026-12-01 show: 14780, #14780, "14780", 14780 zzzzqqq, NOT 14780 zzzzqqq,
        // "zzzzqqq 14780", 14780 -in:title, ( 14780 ), "14780, 14780" and 14780 before a tab,
        // line feed, vertical tab, form feed or carriage return and zzzzqqq found 14780,
        // 14780 14781 and 14780 OR 14781 found both, and 14780 in:title, in:body, in:xyz,
        // 14780 is:open, x.14780, x_14780, 014780, 14780-14781, (14780), 14780), (14780,
        // (#14780), -14780 zzzzqqq, +14780, 14780, ""14780"", 14780"", ""14780,
        // zzzzqqq 14780"" and 14780 before a non-breaking space and zzzzqqq found nothing
        assert_eq!(rest, expected, "{text}");
        assert_eq!(graphql, expected, "{text}");
    }

    // When the number and a word of other titles are searched
    let (rest, graphql) = found("14780 OR pane").await;

    // Then the issue of the number ranks first, as 14780 OR codeql gave 14780 first of 110
    assert_eq!((rest.len(), rest.first()), (3, Some(&closed.to_owned())));
    assert_eq!(graphql.len(), 3);
}

#[tokio::test]
async fn a_word_that_only_sets_the_search_or_an_unpaired_parenthesis_leaves_or_and_not_to_the_words()
 {
    // Given the search records, and the issues that parser and parser OR proposal find through
    // GraphQL and REST
    let server = server().await;
    let graphql = async |text: &str| {
        let mut found = titles(&server, fixture::ALICE_TOKEN, text).await;
        found.sort();
        found
    };
    let rest = async |text: &str| -> Vec<String> {
        let query = text.replace(' ', "+").replace('"', "%22");
        let found = rest_json(&server, &format!("q={query}")).await;
        let mut found: Vec<String> = item_titles(&found).into_iter().map(str::to_owned).collect();
        found.sort();
        found
    };
    let public = |text: &str| format!("repo:acme/public {text}");
    let parser = graphql(&public("parser")).await;
    let either = graphql(&public("parser OR proposal")).await;
    assert!(!parser.is_empty() && either.len() > parser.len());
    let either_rest = rest(&public("parser OR proposal")).await;
    for text in [
        "parser sort:created-desc OR proposal",
        "parser sort:bogus OR proposal",
        "parser in:xyz OR proposal",
        "parser OR in:xyz proposal",
        "parser OR sort:created-desc proposal",
        "parser -no:label OR proposal",
        r#"parser "" OR proposal"#,
        "parser) OR proposal",
    ] {
        // When the text is searched in acme/public
        let text = public(text);
        let (found, found_rest) = (graphql(&text).await, rest(&text).await);

        // Then the OR joins parser and proposal, as live searches of these texts with must and
        // readme found the 925 results of must OR readme
        assert_eq!(found, either, "{text}");
        assert_eq!(found_rest, either_rest, "{text}");
    }

    // When NOT stands before a word that only sets the search
    let not = public("parser NOT in:xyz crashes");
    let without = ["Fix the parser", "Write docs"];

    // Then NOT leaves out the word after it, as live octocat/Hello-World searches found 905
    // items for both readme NOT in:xyz must and readme NOT must
    assert_eq!(graphql(&not).await, without);
    assert_eq!(rest(&not).await, without);
    for text in [
        "in:title OR parser",
        "parser OR sort:created-desc",
        "OR parser",
        "parser OR",
    ] {
        // When an OR lacks a word on a side once such words are left out
        let (found, found_rest) = (graphql(text).await, rest(text).await);

        // Then the search finds nothing, as live REST searches of in:title OR readme did
        assert_eq!(found, Vec::<String>::new(), "{text}");
        assert_eq!(found_rest, Vec::<String>::new(), "{text}");
    }
}

#[tokio::test]
async fn a_sha_finds_the_pull_request_of_its_commit_only_without_an_in_scope() {
    // Given the open pull request Proposal alpha with head 1a1a1a1 and test merge 2222222, and
    // the merged pull request Fix the parser, merged as 3333333
    let server = server().await;
    let (head, test_merge, merge) = ("1a".repeat(20), "2".repeat(40), "3".repeat(40));
    let (upper, mixed) = (head[..8].to_uppercase(), format!("1A{}", &head[2..8]));
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            for (number, head_sha, merge_sha) in [(1, Some(&head), &test_merge), (3, None, &merge)]
            {
                let mut issue = tx
                    .table::<Issues>()
                    .by_number(PUBLIC, number)
                    .map(|i| (**i).clone())
                    .ok_or_else(ApiError::not_found)?;
                let pull = issue.pull.as_mut().ok_or_else(ApiError::not_found)?;
                if let Some(sha) = head_sha {
                    pull.head.sha.clone_from(sha);
                }
                pull.merge_commit_sha = Some(merge_sha.clone());
                tx.table_mut::<Issues>()
                    .replace(issue)
                    .map_err(|e| ApiError::internal(e.to_string()))?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("set the pull request commits: {e:?}"));
    let found = async |text: &str| {
        let found = rest_json(&server, &format!("q=repo:acme/public+{text}")).await;
        item_titles(&found)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let none: &[&str] = &[];
    for (text, expected) in [
        (&head[..7], &["Proposal alpha"][..]),
        (&upper[..], none),
        (&mixed[..], none),
        (&merge[..], &["Fix the parser"][..]),
        (&test_merge[..], none),
        (&format!("{head}+in:title")[..], none),
        (&format!("{head}+in:body")[..], none),
        (&format!("{head}+in:comments")[..], none),
        (&format!("{head}+in:xyz")[..], none),
        (&format!("{head}+in:title,xyz")[..], none),
        (&format!("{head}+-in:title")[..], &["Proposal alpha"][..]),
        (&format!("{head}+in:")[..], &["Proposal alpha"][..]),
    ] {
        // When the SHA is searched
        let titles = found(text).await;

        // Then a head or merge commit finds its pull request, but not a SHA with a capital
        // letter, a test merge or a search with a positive in: value, also an unknown one, as
        // live cli/cli searches of the head d0d4c8b0 of 15134 (not d0D4c8b0 or D0D4C8B0), the
        // merge aec38089 of 15175 and the test merge dd965928 of the open 15196 showed
        assert_eq!(titles, expected, "{text}");
    }

    let short = &head[..7];
    for (text, expected) in [
        (format!("{short}+zzz"), &["Proposal alpha"][..]),
        (format!("{short}+zzz+NOT+yyy"), &["Proposal alpha"][..]),
        (format!("zzz+NOT+{short}"), &["Proposal alpha"][..]),
        (format!("zzz+-{short}"), &["Proposal alpha"][..]),
        (format!("zzz+%22{short}%22"), &["Proposal alpha"][..]),
        (format!("%22{short}+zzz%22"), &["Proposal alpha"][..]),
        (format!("zzz+({short})"), &["Proposal alpha"][..]),
        (format!("{short}+is:issue"), none),
        (format!("{short}+NOT+NOT+zzz"), none),
        (format!("{short}+OR"), none),
        (format!("x.{short}"), &["Proposal alpha"][..]),
        (format!("{short}.x"), &["Proposal alpha"][..]),
        (format!("x-{short}"), &["Proposal alpha"][..]),
        (format!("{short}/x"), &["Proposal alpha"][..]),
        (format!("x_{short}"), none),
        (format!("{short}_x"), none),
        (format!("%C3%A9{short}"), none),
    ] {
        // When the SHA stands among words that no item holds
        let titles = found(&text).await;

        // Then it still finds its pull request, also negated, quoted or in a phrase, unless a
        // qualifier leaves it out or the text finds nothing, as live cli/cli searches on
        // 2026-12-01 found 15134 for d0d4c8b0 zzzzqqq, d0d4c8b0 zzzzqqq NOT yyyyxxx,
        // zzzzqqq NOT d0d4c8b0, zzzzqqq -d0d4c8b0, zzzzqqq "d0d4c8b0", "d0d4c8b0 zzzzqqq" and
        // zzzzqqq (d0d4c8b0), but nothing for d0d4c8b0 is:issue, d0d4c8b0 NOT NOT zzzzqqq and
        // d0d4c8b0 OR. A dot, dash or slash ends the SHA, but an underscore or a letter joins
        // it to the word, as x.d0d4c8b0, d0d4c8b0.x, x-d0d4c8b0 and d0d4c8b0/x found 15134,
        // and x_d0d4c8b0, d0d4c8b0_x and éd0d4c8b0 found nothing
        assert_eq!(titles, expected, "{text}");
    }

    // When two SHAs and a SHA OR a word are searched
    let mut both = found(&format!("{short}+{}", &merge[..7])).await;
    both.sort();
    let either = found(&format!("{short}+OR+parser")).await;

    // Then the search finds each pull request of a SHA beside what the words find, first, as
    // live d0d4c8b0 ab92c21a found 15134 and 14837, and d0d4c8b0 OR codeql found the 109
    // results of codeql with 15134 first
    assert_eq!(both, ["Fix the parser", "Proposal alpha"]);
    let mut expected = vec!["Proposal alpha".to_owned()];
    expected.extend(found("parser").await);
    assert_eq!(either, expected);

    // When parser is searched with a negated in: value
    let negated = found("parser+-in:title").await;

    // Then the value is ignored, as live searches of readme -in:title found what readme found
    assert_eq!(negated, found("parser").await);

    // When parser is searched in:comment, a field name that GitHub does not know
    let singular = found("parser+in:comment").await;

    // Then it reads the title and the body as an unknown field name does, as live
    // octocat/Hello-World searches found 917 items for readme in:comment and 67 for readme
    // in:comments
    assert_eq!(singular, ["Parser crashes", "Fix the parser", "Write docs"]);
}

#[tokio::test]
async fn a_first_empty_quoted_text_before_another_word_finds_nothing() {
    // Given the search records, and the issues that parser finds through GraphQL and REST
    let server = server().await;
    let graphql = async |text: &str| {
        let mut found = titles(
            &server,
            fixture::ALICE_TOKEN,
            &format!("repo:acme/public {text}"),
        )
        .await;
        found.sort();
        found
    };
    let rest = async |text: &str| -> Vec<String> {
        let query = format!("repo:acme/public {text}")
            .replace(' ', "+")
            .replace('"', "%22");
        let found = rest_json(&server, &format!("q={query}")).await;
        let mut found: Vec<String> = item_titles(&found).into_iter().map(str::to_owned).collect();
        found.sort();
        found
    };
    let parser = graphql("parser").await;
    assert!(!parser.is_empty() && graphql("").await.len() > parser.len());
    for (text, same_as) in [
        (r#""" parser"#, None),
        (r#""" OR parser"#, None),
        (r#""" NOT parser"#, None),
        (r#""" "" parser"#, None),
        (r#"""parser"#, None),
        (r#"sort:created-desc "" parser"#, None),
        (r#"parser """#, Some("parser")),
        (r#"parser OR """#, Some("parser")),
        (r#"("") parser"#, Some("parser")),
        (r#"NOT "" parser"#, Some("parser")),
        (r#"""#, Some("")),
        (r#""" """#, Some("")),
        ("(in:title) parser", None),
        ("(is:open) parser", None),
        ("parser (in:title)", None),
        ("(in:title parser)", None),
        ("(in:title) OR parser", Some("parser")),
    ] {
        // When the text is searched in acme/public
        let (found, found_rest) = (graphql(text).await, rest(text).await);

        // Then a first empty quoted text finds nothing when another word follows, as live
        // octocat/Hello-World searches of these texts with readme showed
        let (expected, expected_rest) = match same_as {
            Some(other) => (graphql(other).await, rest(other).await),
            None => (Vec::new(), Vec::new()),
        };
        assert_eq!(found, expected, "{text}");
        assert_eq!(found_rest, expected_rest, "{text}");
    }
}

#[tokio::test]
async fn a_search_in_comments_finds_a_review_comment() {
    // Given a review comment on the pull request Fix the parser that thanks for a grammar fix
    let server = server().await;

    // When comments are searched for grammar through GraphQL, and through REST with the
    // text-match media type
    let titles = titles(
        &server,
        fixture::ALICE_TOKEN,
        "repo:acme/public grammar in:comments",
    )
    .await;
    let found = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        "q=grammar+in:comments+repo:acme/public",
        TEXT_MATCH,
    )
    .await
    .json();

    // Then both find the pull request, and the match names the review comment, as live GitHub
    // answers a match in a review comment, with the fragment as the plain text of the Markdown
    // body that ends in a line break, as every live body fragment does
    assert_eq!(titles, ["Fix the parser"]);
    assert_eq!(item_titles(&found), ["Fix the parser"]);
    let base = repositories_url(&found);
    assert_eq!(
        found["items"][0]["text_matches"],
        json!([{"object_url": format!("{base}/pulls/comments/{REVIEW_COMMENT_ID}"),
                "object_type": "ReviewComment", "property": "body",
                "fragment": "Thanks for the grammar fix\n",
                "matches": [{"text": "grammar", "indices": [15, 22]}]}])
    );
}

#[tokio::test]
async fn a_search_without_results_has_no_links_on_any_page() {
    // Given the search records
    let server = server().await;

    // When a search that finds nothing reads its fourth page
    let answer = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        "q=repo:acme/public+zznothing&per_page=2&page=4",
        "application/vnd.github+json",
    )
    .await;

    // Then it answers with no Link header, as live GitHub did for such a search
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.json()["total_count"], 0);
    assert_eq!(answer.header("link"), "");
}

#[tokio::test]
async fn an_app_user_token_must_name_issues_or_pulls() {
    // Given a GitHub App user token
    let server = server().await;
    let json = "application/vnd.github+json";

    for (kind, status) in [
        ("", StatusCode::UNPROCESSABLE_ENTITY),
        ("+type:issue", StatusCode::UNPROCESSABLE_ENTITY),
        ("+is:issue", StatusCode::OK),
        ("+is:pr", StatusCode::OK),
    ] {
        // When it searches without a kind, with type:, or with is:
        let answer = rest(
            &server,
            Some(APP_USER_TOKEN),
            &format!("q=parser+repo:acme/public{kind}"),
            json,
        )
        .await;

        // Then only a search that names one kind with is: answers, as the docs ask for
        // is:issue or is:pull-request from user access tokens
        assert_eq!(answer.status, status, "{kind}");
    }
}

#[tokio::test]
async fn a_semantic_search_needs_a_sign_in_and_falls_back_on_quoted_text() {
    // Given the search records
    let server = server().await;
    let json = "application/vnd.github+json";

    // When a semantic search runs without a token, and with one for a quoted phrase and a word
    let anonymous = rest(&server, None, "q=parser&search_type=semantic", json).await;
    let quoted = rest_json(
        &server,
        "q=%22fix+the%22+repo:acme/public+is:issue&search_type=semantic",
    )
    .await;
    let word = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        "q=parser+repo:acme/public+is:issue&search_type=hybrid",
        json,
    )
    .await;

    // Then it needs a sign-in, a quoted phrase falls back to a lexical search, and a word does
    // not, in the semantic limit of 10 a minute that the docs give
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    assert_eq!(quoted["search_type"], "lexical");
    assert_eq!(quoted["lexical_fallback_reason"], json!(["quoted_text"]));
    assert_eq!(word.header("x-ratelimit-limit"), "10");
    let word = word.json();
    assert_eq!(word["search_type"], "hybrid");
    assert_eq!(word.get("lexical_fallback_reason"), None);

    // When a semantic search reads only comments, or only the repositories of a user who has none
    let comments = rest_json(
        &server,
        "q=grammar+in:comments+repo:acme/public&search_type=semantic",
    )
    .await;
    let nothing = rest_json(&server, "q=parser+user:dave&search_type=semantic").await;

    // Then each falls back for the reason that GitHub's enum names
    assert_eq!(comments["search_type"], "lexical");
    assert_eq!(
        comments["lexical_fallback_reason"],
        json!(["only_non_semantic_fields_requested"])
    );
    assert_eq!(nothing["total_count"], 0);
    assert_eq!(
        nothing["lexical_fallback_reason"],
        json!(["no_accessible_repos"])
    );

    // When another route gets search_type=semantic in its query
    let zen = GoGithub::new(&server)
        .with_token(fixture::ALICE_TOKEN)
        .get("zen?search_type=semantic")
        .await;

    // Then it keeps the signed-in core limit, as the semantic limit is a search limit
    assert_eq!(zen.header("x-ratelimit-resource"), "core");
    assert_eq!(zen.header("x-ratelimit-limit"), "5000");

    // When a search repeats search_type and its last value is lexical
    let repeated = rest(
        &server,
        Some(fixture::ALICE_TOKEN),
        "q=parser+repo:acme/public&search_type=semantic&search_type=lexical",
        json,
    )
    .await;

    // Then the search and its limit both read the last value, as GitHub reads a repeated
    // parameter
    assert_eq!(repeated.json()["search_type"], "lexical");
    assert_eq!(repeated.header("x-ratelimit-limit"), "30");
}

fn approvals_on_main(id: i64, approvals: u32) -> Ruleset {
    Ruleset {
        id,
        node_id: node_id::entity(node_id::RULESET, id),
        source_type: RulesetSource::Repository,
        source_id: PUBLIC,
        repo_id: Some(PUBLIC),
        name: "reviews".to_owned(),
        target: RulesetTarget::Branch,
        enforcement: Enforcement::Active,
        bypass_actors: Vec::new(),
        conditions: Some(json!({"ref_name": {"include": ["refs/heads/main"], "exclude": []}})),
        rules: vec![Rule {
            rule_type: "pull_request".to_owned(),
            parameters: Some(json!({"dismiss_stale_reviews_on_push": false,
                                    "require_code_owner_review": false,
                                    "require_last_push_approval": false,
                                    "required_approving_review_count": approvals,
                                    "required_review_thread_resolution": false})),
        }],
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

#[tokio::test]
async fn a_review_search_reads_reviewers_with_write_access_with_or_without_a_review_rule() {
    // Given pull requests by bob on main without a review rule: one that alice, an admin,
    // approves, one that only carol, who cannot write, approves after a comment of alice,
    // one by alice without a review, and one on develop where alice asked for changes and
    // then commented, as live searches of sindresorhus/execa and NixOS/nixpkgs read them on
    // 2026-12-01
    let server = &server().await;
    let store = &server.server.services().store;
    store
        .update_quiet(|tx| {
            let at = Timestamp::SEED;
            let later = at.plus_seconds(60);
            review_by(tx, 1, fixture::ALICE_ID, (ReviewState::Approved, ""), at)?;
            review_by(tx, 6, fixture::ALICE_ID, (ReviewState::Commented, "hm"), at)?;
            review_by(tx, 6, fixture::CAROL_ID, (ReviewState::Approved, ""), later)?;
            review_by(
                tx,
                3,
                fixture::ALICE_ID,
                (ReviewState::ChangesRequested, ""),
                at,
            )?;
            review_by(
                tx,
                3,
                fixture::ALICE_ID,
                (ReviewState::Commented, "ok"),
                later,
            )
        })
        .unwrap_or_else(|e| panic!("seed the reviews: {e:?}"));
    let found = |query: &'static str| async move {
        let query = format!("q=repo:acme/public+is:pr+{}", query.replace(' ', "+"));
        let found = rest_json(server, &query).await;
        let mut found: Vec<String> = item_titles(&found).into_iter().map(str::to_owned).collect();
        found.sort_unstable();
        found
    };
    let (alpha, beta, fix, old) = (
        "Proposal alpha",
        "Proposal beta",
        "Fix the parser",
        "Old proposal",
    );
    // When the pull requests are searched by review state
    // Then an approval or a change request counts only from a reviewer with write access, a
    // comment counts for neither, the last known review: qualifier wins, else an unknown one
    // finds nothing, a -review: counts only without either, and nothing needs a review
    for (query, expected) in [
        ("review:approved", vec![alpha]),
        ("review:changes_requested", vec![fix]),
        ("review:none", vec![old, beta]),
        ("review:required", vec![]),
        ("review:changes_requested review:approved", vec![alpha]),
        ("review:approved review:changes_requested", vec![fix]),
        ("-review:approved review:approved", vec![alpha]),
        ("review:approved -review:approved", vec![alpha]),
        (
            "-review:approved -review:changes_requested",
            vec![old, beta],
        ),
        ("review:zzz", vec![]),
        ("review:zzz review:approved", vec![alpha]),
        ("review:approved review:zzz", vec![alpha]),
        ("review:zzz -review:approved", vec![]),
        ("-review:zzz", vec![fix, old, alpha, beta]),
    ] {
        assert_eq!(found(query).await, expected, "{query}");
    }

    // When a rule on main asks for one approval, as on cli/cli
    let rule = store
        .update_quiet(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Rulesets>()
                .insert(approvals_on_main(id, 1))?;
            Ok(id)
        })
        .unwrap_or_else(|e| panic!("seed the rule: {e:?}"));

    // Then the pull requests on main that are not approved need a review and still have none
    for (query, expected) in [
        ("review:approved", vec![alpha]),
        ("review:required", vec![old, beta]),
        ("review:none", vec![old, beta]),
        ("review:changes_requested", vec![fix]),
    ] {
        assert_eq!(found(query).await, expected, "{query}");
    }

    // When the rule asks for two approvals
    store
        .update_quiet(|tx| {
            tx.table_mut::<Rulesets>()
                .replace(approvals_on_main(rule, 2))?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("change the rule: {e:?}"));

    // Then the pull request with one approval still needs a review but has one, as cli/cli
    // #9541 was found by review:required and not by review:none on 2026-12-02
    for (query, expected) in [
        ("review:approved", vec![]),
        ("review:required", vec![old, alpha, beta]),
        ("review:none", vec![old, beta]),
        ("review:changes_requested", vec![fix]),
    ] {
        assert_eq!(found(query).await, expected, "{query}");
    }
}

#[tokio::test]
async fn a_rest_empty_type_or_blank_head_or_base_is_ignored_while_a_blank_type_or_is_finds_nothing()
{
    // Given acme/public, which holds issues and pull requests
    let server = server().await;
    let titles = async |query: &str| {
        let found = rest_json(&server, &format!("q=repo:acme/public+{query}")).await;
        let mut titles: Vec<String> = item_titles(&found).into_iter().map(str::to_owned).collect();
        titles.sort_unstable();
        titles
    };
    let (all, issues) = (titles("").await, titles("is:issue").await);
    assert!(!issues.is_empty() && issues.len() < all.len());

    let mut ignored = Vec::new();
    for query in [
        "type:",
        "type:%22%22",
        "head:",
        "-head:",
        "base:",
        "-base:",
        "head:%22+%22",
        "head:%22+++%22",
        "head:%22%09%22",
        "head:%22%C2%A0%22",
        "head:%22%E3%80%80%22",
        "-head:%22+%22",
        "base:%22+%22",
        "-base:%22+%22",
    ] {
        // When alice searches with an empty or blank value
        ignored.push(titles(query).await);
    }
    let mut kept = Vec::new();
    for query in ["is:issue+head:", "is:issue+head:%22+%22"] {
        kept.push(titles(query).await);
    }
    let mut none = Vec::new();
    for query in [
        "is:",
        "is:%22+%22",
        "type:%22+%22",
        "type:%22%09%22",
        "head:%22+%22+head:zzz",
    ] {
        none.push(titles(query).await);
    }

    // Then each finds what live jquery/jquery searches found: every item for an empty type:,
    // or an empty or blank head: or base:, negated or not, and nothing for an empty or blank
    // is: or a blank type:
    assert_eq!(ignored, vec![all; 14]);
    assert_eq!(kept, vec![issues; 2]);
    assert_eq!(none, vec![Vec::<String>::new(); 5]);
}

#[tokio::test]
async fn a_rest_scope_name_ignores_trailing_spaces_but_not_a_tab_a_leading_space_or_a_person() {
    // Given acme/public, which holds issues and pull requests, and bob, who wrote some of them
    let server = server().await;
    let titles = async |query: &str| {
        let found = rest_json(&server, &format!("q={query}")).await;
        let mut titles: Vec<String> = item_titles(&found).into_iter().map(str::to_owned).collect();
        titles.sort_unstable();
        titles
    };
    let answer = async |query: &str| {
        let answer = rest(
            &server,
            Some(fixture::ALICE_TOKEN),
            &format!("q={query}"),
            "application/vnd.github+json",
        )
        .await;
        (answer.status, answer.json())
    };
    let public = titles("repo:acme/public").await;
    let issues = titles("user:acme+is:issue").await;
    let unknown = answer("repo:acme/zzzzzzqq").await;
    let nobody = answer("repo:acme/public+author:zzzzzzqq-nouser-x").await;
    assert_ne!(
        titles("repo:acme/public+author:bob").await,
        Vec::<String>::new()
    );
    assert_eq!(unknown.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(nobody.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_ne!(unknown.1, nobody.1);

    // When alice names a repository or an owner with trailing spaces
    let mut spaced = Vec::new();
    for query in [
        "repo:%22acme/public+%22",
        "repo:%22acme/public++%22",
        "repo:%22acme+/public%22",
        "repo:%22ACME/public+%22",
    ] {
        spaced.push(titles(query).await);
    }
    let mut spaced_owner = Vec::new();
    for query in ["user:%22acme+%22+is:issue", "org:%22acme++%22+is:issue"] {
        spaced_owner.push(titles(query).await);
    }
    // And with a trailing tab, a leading space, or a person with a trailing space
    let mut refused = Vec::new();
    for query in [
        "repo:%22acme/public%09%22",
        "repo:%22+acme/public%22",
        "user:%22acme%09%22+is:issue",
        "repo:acme/public+author:%22bob+%22",
    ] {
        refused.push(answer(query).await);
    }

    // Then trailing spaces find what the plain name finds, while a tab, a leading space or a
    // person with a trailing space names nobody, as live jquery/jquery searches showed
    assert_eq!(spaced, vec![public; 4]);
    assert_eq!(spaced_owner, vec![issues; 2]);
    assert_eq!(refused, [unknown.clone(), unknown.clone(), unknown, nobody]);
}

#[tokio::test]
async fn a_rest_count_date_or_draft_value_reads_without_the_white_space_or_nul_around_it() {
    // Given acme/public, whose items differ in comments, draft state and creation time
    let server = server().await;
    let titles = async |query: &str| {
        let found = rest_json(&server, &format!("q=repo:acme/public+{query}")).await;
        let mut titles: Vec<String> = item_titles(&found).into_iter().map(str::to_owned).collect();
        titles.sort_unstable();
        titles
    };
    assert_ne!(titles("draft:false").await, titles("").await);

    let (mut spaced, mut plain) = (Vec::new(), Vec::new());
    for (with_spaces, without) in [
        ("comments:%22+1%22", "comments:1"),
        ("comments:%221+%22", "comments:1"),
        ("comments:%22+%3E0%22", "comments:%3E0"),
        ("comments:%22%3E+0%22", "comments:%3E0"),
        ("comments:%220+..1%22", "comments:0..1"),
        ("comments:1+-comments:%22+1%22", "comments:1+-comments:1"),
        (
            "comments:%3E0+-comments:%22%3E+0%22",
            "comments:%3E0+-comments:%3E0",
        ),
        (
            "comments:1..1+-comments:%221+..1%22",
            "comments:1..1+-comments:1..1",
        ),
        ("comments:%22*+..1%22", "comments:*..1"),
        ("comments:%221..+*%22", "comments:1..*"),
        (
            "created:%3E2026-01-01T00:00:03Z+-created:%22%3E+2026-01-01T00:00:03Z%22",
            "created:%3E2026-01-01T00:00:03Z+-created:%3E2026-01-01T00:00:03Z",
        ),
        ("created:%22*+..2100-01-01%22", "created:*..2100-01-01"),
        ("created:%22+%3E2100-01-01%22", "created:%3E2100-01-01"),
        ("created:%22%3E+2100-01-01%22", "created:%3E2100-01-01"),
        ("created:%22%3C+2100-01-01%22", "created:%3C2100-01-01"),
        (
            "created:%222000-01-01..+2100-01-01%22",
            "created:2000-01-01..2100-01-01",
        ),
        (
            "created:%22+2000-01-01..2100-01-01+%22",
            "created:2000-01-01..2100-01-01",
        ),
        ("draft:%22+true%22", "draft:true"),
        ("draft:%22%09true%22", "draft:true"),
        ("draft:%22+false%22", "draft:false"),
        ("draft:%22+%22", "draft:false"),
        ("draft:%22+true%22+-draft:true", "draft:true+-draft:true"),
        ("archived:%22+true%22", "archived:true"),
        ("archived:%22+%22", ""),
        ("comments:%22%001%22", "comments:1"),
        ("comments:%22%00%3E0%22", "comments:%3E0"),
        ("comments:%221%00%22", "comments:1"),
        ("comments:1+-comments:%22%001%22", "comments:1+-comments:1"),
        ("draft:%22%00true%22", "draft:true"),
        ("archived:%22%00true%22", "archived:true"),
        (
            "created:%22%002026-01-01T00:00:02..2026-01-01T00:00:04%00%22",
            "created:2026-01-01T00:00:02..2026-01-01T00:00:04",
        ),
    ] {
        // When alice searches with spaces, a tab or a NUL around the value
        spaced.push(titles(with_spaces).await);
        plain.push(titles(without).await);
    }

    // Then each finds what the bare value finds, as live jquery/jquery searches showed
    assert_eq!(spaced, plain);
}

#[tokio::test]
async fn a_rest_count_or_date_range_is_the_first_word_pair_around_its_dots() {
    // Given acme/public, whose items differ in comments and creation time
    let server = server().await;
    let titles = async |query: &str| {
        let found = rest_json(&server, &format!("q=repo:acme/public+{query}")).await;
        let mut titles: Vec<String> = item_titles(&found).into_iter().map(str::to_owned).collect();
        titles.sort_unstable();
        titles
    };
    for query in [
        "comments:1..1",
        "-comments:1..1",
        "created:2026-01-01T00:00:02..2026-01-01T00:00:04",
        "-created:2026-01-01T00:00:02..2026-01-01T00:00:04",
    ] {
        assert_ne!(titles(query).await, Vec::<String>::new(), "{query}");
    }

    let (mut read, mut plain) = (Vec::new(), Vec::new());
    for (with_dots, without) in [
        ("comments:%221+...+1%22", "comments:1..1"),
        ("comments:%221+...1%22", "comments:1..1"),
        ("comments:%22x+1..1+y%22", "comments:1..1"),
        ("comments:1..1+-comments:%221+...+1%22", "-comments:1..1"),
        ("comments:1..1+-comments:%221..1+x%22", "-comments:1..1"),
        (
            "created:%222026-01-01T00:00:02+...+2026-01-01T00:00:04%22",
            "created:2026-01-01T00:00:02..2026-01-01T00:00:04",
        ),
        (
            "created:%222026-01-01T00:00:04+...+2026-01-01T00:00:02%22",
            "created:2026-01-01T00:00:02..2026-01-01T00:00:04",
        ),
        (
            "created:2026-01-01T00:00:04..2026-01-01T00:00:02+-created:2026-01-01T00:00:02..2026-01-01T00:00:04",
            "-created:2026-01-01T00:00:02..2026-01-01T00:00:04",
        ),
        (
            "created:2026-01-01T00:00:02..2026-01-01T00:00:04+-created:%222026-01-01T00:00:04+..2026-01-01T00:00:02%22",
            "-created:2026-01-01T00:00:02..2026-01-01T00:00:04",
        ),
    ] {
        // When alice searches with a range among white space, a third dot or other words
        read.push(titles(with_dots).await);
        plain.push(titles(without).await);
    }

    // Then the range is the first word, `..` and word, a third dot after white space joins
    // the `..`, a reversed date range cancels its ordered form, and the rest is ignored, as
    // live jquery/jquery searches showed
    assert_eq!(read, plain);

    // When the negated range keeps its third dot in its first word
    let kept = titles("comments:1..1+-comments:%221...+1%22").await;

    // Then it has another text and drops no positive one, as live
    // comments:1..5 -comments:"1... 5" found nothing
    assert_eq!(kept, Vec::<String>::new());
}
