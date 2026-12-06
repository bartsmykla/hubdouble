use std::collections::BTreeMap;

use http::{Method, StatusCode};
use hubdouble_model::{
    Access, Reaction, ReactionContent, ReactionSubjectKind, Timestamp, Token, TokenKind, node_id,
};
use hubdouble_store::{Accounts, Installations, Issues, Reactions, Tokens};
use hubdouble_testkit::fixture::{self, ALICE_ID, ALICE_TOKEN, BOB_TOKEN, CAROL_TOKEN};
use hubdouble_testkit::{Answer, GoGithub, Graphql, TestServer};
use serde_json::{Value, json};

const SEARCH: &str = "query($query: String!) {
  search(query: $query, type: ISSUE, first: 100) {
    issueCount
    nodes { ... on PullRequest { number } ... on Issue { number } }
  }
}";

const MEMBERS_APP_ID: i64 = 4201;
const MEMBERS_INSTALLATION_ID: i64 = 5201;

async fn server() -> TestServer {
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for entry in fixture::seed() {
        builder = builder.entry(entry);
    }
    builder
        .entry(json!({
            "kind": "app", "id": MEMBERS_APP_ID, "slug": "members-app", "name": "Members App",
            "owner": fixture::ORG, "public_key": fixture::APP_PUBLIC_KEY,
            "permissions": {"members": "read", "metadata": "read", "pull_requests": "read"},
            "events": [],
        }))
        .entry(json!({
            "kind": "installation", "id": MEMBERS_INSTALLATION_ID, "app": "members-app",
            "account": fixture::ORG,
            "permissions": {"members": "read", "metadata": "read", "pull_requests": "read"},
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Secret", "privacy": "secret",
            "members": [{"login": "alice"}],
            "repositories": [{"repository": "acme/public", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "team", "org": "acme", "name": "Reviewers",
            "repositories": [{"repository": "acme/public", "permission": "read"}],
        }))
        .entry(json!({
            "kind": "pull_request", "repository": "acme/public", "user": "alice",
            "title": "Ship the feature", "head": "feature", "base": "main",
        }))
        .start()
        .await
}

fn insert_app_tokens(server: &TestServer, tokens: &[(&str, i64, Option<i64>)]) {
    server
        .server
        .services()
        .store
        .update(|tx| {
            for &(token, app_id, installation_id) in tokens {
                let id = tx.next_id();
                tx.table_mut::<Tokens>().insert(Token {
                    id,
                    token: token.into(),
                    kind: if installation_id.is_some() {
                        TokenKind::Installation
                    } else {
                        TokenKind::User
                    },
                    user_id: installation_id.is_none().then_some(ALICE_ID),
                    app_id: Some(app_id),
                    installation_id,
                    repo_ids: None,
                    permissions: BTreeMap::new(),
                    scopes: Vec::new(),
                    expires_at: None,
                    revoked: false,
                    owner_seeded: true,
                    created_at: Timestamp::SEED,
                })?;
            }
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));
}

fn created(answer: &Answer) -> Value {
    assert!(
        answer.status.is_success(),
        "{} {}",
        answer.status,
        String::from_utf8_lossy(&answer.body)
    );
    answer.json()
}

async fn numbers(client: &GoGithub, query: &str) -> Vec<i64> {
    let body = Graphql::new(client.clone())
        .query(
            SEARCH,
            &json!({"query": format!("repo:acme/public {query}")}),
        )
        .await
        .json();
    let found = &body["data"]["search"];
    let numbers: Vec<i64> = found["nodes"]
        .as_array()
        .unwrap_or_else(|| panic!("{query}: {body}"))
        .iter()
        .filter_map(|n| n["number"].as_i64())
        .collect();
    assert_eq!(found["issueCount"], numbers.len(), "{query}");
    numbers
}

async fn rest_numbers(client: &GoGithub, search: &str) -> Vec<i64> {
    let answer = client.get(&format!("search/issues?{search}")).await;
    created(&answer)["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{search}: items"))
        .iter()
        .filter_map(|item| item["number"].as_i64())
        .collect()
}

async fn public_issues(alice: &GoGithub, titles: impl IntoIterator<Item = String>) -> Vec<i64> {
    let mut issues = Vec::new();
    for title in titles {
        let issue = created(
            &alice
                .post("repos/acme/public/issues", &json!({"title": title}))
                .await,
        );
        issues.push(issue["number"].as_i64().unwrap_or_default());
    }
    issues
}

fn react(server: &TestServer, reactions: &[(i64, i64, ReactionContent)]) {
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            for &(number, user_id, content) in reactions {
                let issue = tx
                    .table::<Issues>()
                    .in_repo(fixture::PUBLIC_REPO_ID)
                    .find(|i| i.number == number)
                    .map_or(0, |i| i.id);
                let id = tx.next_id();
                tx.table_mut::<Reactions>().insert(Reaction {
                    id,
                    node_id: node_id::entity(node_id::REACTION, id),
                    repo_id: fixture::PUBLIC_REPO_ID,
                    subject_kind: ReactionSubjectKind::Issue,
                    subject_id: issue,
                    user_id,
                    content,
                    created_at: Timestamp::SEED,
                })?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the reactions: {e}"));
}

#[tokio::test]
async fn a_team_qualifier_matches_only_a_team_the_searcher_can_see() {
    let server = server().await;
    let alice = GoGithub::new(&server).with_token(ALICE_TOKEN);

    // Given
    let secret = created(
        &alice
            .post(
                "repos/acme/public/issues",
                &json!({"title": "Ask", "body": "cc @acme/secret"}),
            )
            .await,
    )["number"]
        .clone();
    let closed = created(
        &alice
            .post(
                "repos/acme/public/issues",
                &json!({"title": "Ask", "body": "cc @acme/reviewers"}),
            )
            .await,
    )["number"]
        .clone();
    created(
        &alice
            .post(
                "repos/acme/public/pulls/1/requested_reviewers",
                &json!({"team_reviewers": ["secret", "reviewers"]}),
            )
            .await,
    );

    // When
    let mut seen = Vec::new();
    for token in [ALICE_TOKEN, BOB_TOKEN, CAROL_TOKEN] {
        let client = GoGithub::new(&server).with_token(token);
        let mut row = Vec::new();
        for query in [
            "team:acme/secret",
            "team:ACME/Reviewers",
            "team-review-requested:acme/secret",
            "team-review-requested:acme/reviewers",
        ] {
            row.push(numbers(&client, query).await);
        }
        seen.push(row);
    }

    // Then
    let secret = secret.as_i64().unwrap_or_default();
    let closed = closed.as_i64().unwrap_or_default();
    assert_eq!(
        seen,
        vec![
            vec![vec![secret], vec![closed], vec![1], vec![1]],
            vec![vec![], vec![closed], vec![], vec![1]],
            vec![vec![], vec![], vec![], vec![]],
        ]
    );
}

#[tokio::test]
async fn a_team_qualifier_needs_an_app_installed_on_the_org_with_members_read() {
    // Given alice, an admin of acme, with a user token of the fixture App, whose installation
    // on acme has no members permission, and one of an App installed on acme with
    // members=read, and an installation token of each App
    const USER_WITHOUT_MEMBERS: &str = "ghu_alice_of_the_app_without_members";
    const USER_WITH_MEMBERS: &str = "ghu_alice_of_the_app_with_members";
    const INSTALLATION_WITHOUT_MEMBERS: &str = "ghs_installation_without_members";
    const INSTALLATION_WITH_MEMBERS: &str = "ghs_installation_with_members";
    let server = server().await;
    insert_app_tokens(
        &server,
        &[
            (USER_WITHOUT_MEMBERS, fixture::APP_ID, None),
            (USER_WITH_MEMBERS, MEMBERS_APP_ID, None),
            (
                INSTALLATION_WITHOUT_MEMBERS,
                fixture::APP_ID,
                Some(fixture::INSTALLATION_ID),
            ),
            (
                INSTALLATION_WITH_MEMBERS,
                MEMBERS_APP_ID,
                Some(MEMBERS_INSTALLATION_ID),
            ),
        ],
    );
    created(
        &GoGithub::new(&server)
            .with_token(ALICE_TOKEN)
            .post(
                "repos/acme/public/pulls/1/requested_reviewers",
                &json!({"team_reviewers": ["secret", "reviewers"]}),
            )
            .await,
    );

    // When each token searches for the pull request that requests both teams
    let mut seen = Vec::new();
    for token in [
        USER_WITHOUT_MEMBERS,
        INSTALLATION_WITHOUT_MEMBERS,
        USER_WITH_MEMBERS,
        INSTALLATION_WITH_MEMBERS,
    ] {
        let client = GoGithub::new(&server).with_token(token);
        let mut row = Vec::new();
        for query in [
            "team-review-requested:acme/secret",
            "team-review-requested:acme/reviewers",
        ] {
            row.push(numbers(&client, query).await);
        }
        seen.push(row);
    }

    // Then only the App with members=read on acme resolves acme's teams
    let hidden = vec![vec![], vec![]];
    let found = vec![vec![1], vec![1]];
    assert_eq!(seen, vec![hidden.clone(), hidden, found.clone(), found]);
}

#[tokio::test]
async fn a_team_qualifier_needs_an_active_installation_and_a_token_that_keeps_members() {
    // Given an App installed on acme with members=read, alice's user token of it, and an
    // installation token of it narrowed to permissions without members
    const USER_WITH_MEMBERS: &str = "ghu_alice_of_the_app_with_members";
    const NARROWED: &str = "ghs_installation_narrowed_without_members";
    let server = server().await;
    insert_app_tokens(&server, &[(USER_WITH_MEMBERS, MEMBERS_APP_ID, None)]);
    created(
        &GoGithub::new(&server)
            .with_token(ALICE_TOKEN)
            .post(
                "repos/acme/public/pulls/1/requested_reviewers",
                &json!({"team_reviewers": ["reviewers"]}),
            )
            .await,
    );
    let store = &server.server.services().store;
    store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: NARROWED.into(),
                kind: TokenKind::Installation,
                user_id: None,
                app_id: Some(MEMBERS_APP_ID),
                installation_id: Some(MEMBERS_INSTALLATION_ID),
                repo_ids: None,
                permissions: BTreeMap::from([
                    ("metadata".to_owned(), Access::Read),
                    ("pull_requests".to_owned(), Access::Read),
                ]),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: true,
                created_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));
    let query = "team-review-requested:acme/reviewers";

    // When the narrowed token searches, and the user token searches before and after the
    // installation is suspended
    let narrowed = numbers(&GoGithub::new(&server).with_token(NARROWED), query).await;
    let active = numbers(&GoGithub::new(&server).with_token(USER_WITH_MEMBERS), query).await;
    store
        .update(|tx| {
            let mut installation = (**tx
                .table::<Installations>()
                .get(MEMBERS_INSTALLATION_ID)
                .unwrap())
            .clone();
            installation.suspended_at = Some(Timestamp::SEED);
            tx.table_mut::<Installations>().replace(installation)?;
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));
    let suspended = numbers(&GoGithub::new(&server).with_token(USER_WITH_MEMBERS), query).await;

    // Then
    assert_eq!(narrowed, Vec::<i64>::new());
    assert_eq!(active, vec![1]);
    assert_eq!(suspended, Vec::<i64>::new());
}

#[tokio::test]
async fn a_team_qualifier_needs_sso_for_a_user_token_on_an_org_that_enforces_it() {
    // Given acme enforces SSO, and alice holds a user token of an App with members=read
    const USER_WITH_MEMBERS: &str = "ghu_alice_of_the_app_with_members";
    let server = server().await;
    insert_app_tokens(&server, &[(USER_WITH_MEMBERS, MEMBERS_APP_ID, None)]);
    created(
        &GoGithub::new(&server)
            .with_token(ALICE_TOKEN)
            .post(
                "repos/acme/public/pulls/1/requested_reviewers",
                &json!({"team_reviewers": ["secret"]}),
            )
            .await,
    );
    let store = &server.server.services().store;
    store
        .update(|tx| {
            let mut acme = (**tx.table::<Accounts>().get(fixture::ORG_ID).unwrap()).clone();
            acme.sso_enforced = true;
            tx.table_mut::<Accounts>().replace(acme)?;
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));
    let client = GoGithub::new(&server).with_token(USER_WITH_MEMBERS);
    let query = "team-review-requested:acme/secret";

    // When alice searches before and after she authorizes SSO
    let before = numbers(&client, query).await;
    store
        .update(|tx| hubdouble_auth::record_sso(tx, ALICE_ID, fixture::ORG_ID))
        .unwrap_or_else(|error| panic!("{error}"));
    let after = numbers(&client, query).await;

    // Then
    assert_eq!(before, Vec::<i64>::new());
    assert_eq!(after, vec![1]);
}

#[tokio::test]
async fn a_team_qualifier_needs_an_org_scope_for_a_classic_token() {
    // Given alice, an admin of acme, with a classic token of no scope and one of read:org
    const NO_SCOPE: &str = "ghp_a11ce00000000000000000000000000noscope";
    const READ_ORG: &str = "ghp_a11ce00000000000000000000000000readorg";
    let server = server().await;
    created(
        &GoGithub::new(&server)
            .with_token(ALICE_TOKEN)
            .post(
                "repos/acme/public/pulls/1/requested_reviewers",
                &json!({"team_reviewers": ["secret"]}),
            )
            .await,
    );
    server
        .server
        .services()
        .store
        .update(|tx| {
            for (token, scopes) in [(NO_SCOPE, vec![]), (READ_ORG, vec!["read:org".to_owned()])] {
                let id = tx.next_id();
                tx.table_mut::<Tokens>().insert(Token {
                    id,
                    token: token.into(),
                    kind: TokenKind::Personal,
                    user_id: Some(ALICE_ID),
                    app_id: None,
                    installation_id: None,
                    repo_ids: None,
                    permissions: BTreeMap::new(),
                    scopes,
                    expires_at: None,
                    revoked: false,
                    owner_seeded: true,
                    created_at: Timestamp::SEED,
                })?;
            }
            Ok(())
        })
        .unwrap_or_else(|error| panic!("{error}"));

    // When each token searches for the pull request that requests the secret team
    let mut seen = Vec::new();
    for token in [NO_SCOPE, READ_ORG] {
        let client = GoGithub::new(&server).with_token(token);
        seen.push(numbers(&client, "team-review-requested:acme/secret").await);
    }

    // Then
    assert_eq!(seen, vec![vec![], vec![1]]);
}

#[tokio::test]
async fn reviews_with_a_body_count_as_comments_and_comment_reactions_do_not() {
    let server = server().await;
    let alice = GoGithub::new(&server).with_token(ALICE_TOKEN);
    let bob = GoGithub::new(&server).with_token(BOB_TOKEN);

    // Given
    let comment = created(
        &bob.post(
            "repos/acme/public/issues/1/comments",
            &json!({"body": "Nice"}),
        )
        .await,
    );
    created(
        &alice
            .post(
                &format!(
                    "repos/acme/public/issues/comments/{}/reactions",
                    comment["id"]
                ),
                &json!({"content": "heart"}),
            )
            .await,
    );
    created(
        &bob.post(
            "repos/acme/public/pulls/1/reviews",
            &json!({"event": "COMMENT", "body": "One question"}),
        )
        .await,
    );
    created(
        &bob.post(
            "repos/acme/public/pulls/1/reviews",
            &json!({"event": "APPROVE"}),
        )
        .await,
    );
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            let issue = tx
                .table::<Issues>()
                .in_repo(fixture::PUBLIC_REPO_ID)
                .find(|i| i.number == 1)
                .map_or(0, |i| i.id);
            let id = tx.next_id();
            tx.table_mut::<Reactions>().insert(Reaction {
                id,
                node_id: node_id::entity(node_id::REACTION, id),
                repo_id: fixture::PUBLIC_REPO_ID,
                subject_kind: ReactionSubjectKind::Issue,
                subject_id: issue,
                user_id: ALICE_ID,
                content: ReactionContent::ThumbsUp,
                created_at: Timestamp::SEED,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the reaction: {e}"));

    // When
    let mut seen = Vec::new();
    for query in [
        "comments:2",
        "reactions:1",
        "interactions:3",
        "interactions:>3",
    ] {
        seen.push(numbers(&alice, query).await);
    }

    // Then
    assert_eq!(seen, vec![vec![1], vec![1], vec![1], vec![]]);
}

#[tokio::test]
async fn a_comment_of_a_pending_review_counts_only_after_the_review_is_submitted() {
    let server = server().await;
    let alice = GoGithub::new(&server).with_token(ALICE_TOKEN);
    let bob = GoGithub::new(&server).with_token(BOB_TOKEN);

    // Given
    let review = created(
        &bob.post(
            "repos/acme/public/pulls/1/reviews",
            &json!({"comments": [{"path": "src/feature.txt", "line": 1, "body": "Draft"}]}),
        )
        .await,
    );

    // When
    let pending = numbers(&alice, "comments:>0").await;
    created(
        &bob.post(
            &format!("repos/acme/public/pulls/1/reviews/{}/events", review["id"]),
            &json!({"event": "COMMENT"}),
        )
        .await,
    );
    let submitted = numbers(&alice, "comments:>0").await;

    // Then
    assert_eq!((pending, submitted), (vec![], vec![1]));
}

#[tokio::test]
async fn a_linked_qualifier_counts_only_links_to_a_repository_the_searcher_can_read() {
    // Given acme enforces SSO and has carol as a member, an issue and a pull in acme/public,
    // and a pull and an issue in acme/private that close them across the two repositories
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    let carol_joins = json!({"kind": "org_membership", "org": "acme", "login": "carol"});
    for mut entry in fixture::seed().into_iter().chain([carol_joins]) {
        match entry["id"].as_i64() {
            Some(fixture::ORG_ID) => entry["sso_enforced"] = json!(true),
            Some(fixture::PRIVATE_REPO_ID) => {
                entry["commits"] = json!([{
                    "branch": "fix", "message": "Fix the bug", "files": {"fix.txt": "fixed\n"},
                }]);
            }
            _ => {}
        }
        builder = builder.entry(entry);
    }
    let server = builder.start().await;
    server
        .server
        .services()
        .store
        .update(|tx| hubdouble_auth::record_sso(tx, ALICE_ID, fixture::ORG_ID))
        .unwrap_or_else(|error| panic!("{error}"));
    let alice = GoGithub::new(&server).with_token(ALICE_TOKEN);
    let public_issue = created(
        &alice
            .post("repos/acme/public/issues", &json!({"title": "Public bug"}))
            .await,
    )["number"]
        .clone();
    let private_issue = created(
        &alice
            .post(
                "repos/acme/private/issues",
                &json!({"title": "Private bug"}),
            )
            .await,
    )["number"]
        .clone();
    created(
        &alice
            .post(
                "repos/acme/private/pulls",
                &json!({"title": "Private fix", "head": "fix", "base": "main",
                        "body": format!("Fixes acme/public#{public_issue}")}),
            )
            .await,
    );
    let public_pull = created(
        &alice
            .post(
                "repos/acme/public/pulls",
                &json!({"title": "Public fix", "head": "feature", "base": "main",
                        "body": format!("Fixes acme/private#{private_issue}")}),
            )
            .await,
    )["number"]
        .clone();
    let carol = GoGithub::new(&server).with_token(CAROL_TOKEN);

    // When carol, who can read acme/private, searches acme/public by its links before and
    // after her SSO
    let before = [
        numbers(&carol, "linked:pr").await,
        numbers(&carol, "linked:issue").await,
    ];
    server
        .server
        .services()
        .store
        .update(|tx| hubdouble_auth::record_sso(tx, fixture::CAROL_ID, fixture::ORG_ID))
        .unwrap_or_else(|error| panic!("{error}"));
    let after = [
        numbers(&carol, "linked:pr").await,
        numbers(&carol, "linked:issue").await,
    ];

    // Then she counts the links to acme/private only with SSO
    assert_eq!(before, [Vec::<i64>::new(), Vec::new()]);
    assert_eq!(
        after,
        [
            vec![public_issue.as_i64().unwrap_or_default()],
            vec![public_pull.as_i64().unwrap_or_default()],
        ]
    );
}

#[tokio::test]
async fn a_linked_qualifier_follows_each_edit_of_the_pull_request_body() {
    // Given an issue and a pull request whose body names it without a closing keyword
    let server = server().await;
    let alice = GoGithub::new(&server).with_token(ALICE_TOKEN);
    let issue = created(
        &alice
            .post("repos/acme/public/issues", &json!({"title": "Bug"}))
            .await,
    )["number"]
        .as_i64()
        .unwrap_or_default();
    let path = "repos/acme/public/pulls/1";
    created(
        &alice
            .call_json(
                Method::PATCH,
                path,
                &json!({"body": format!("see #{issue}")}),
            )
            .await,
    );
    let linked = async || {
        [
            numbers(&alice, "linked:pr").await,
            numbers(&alice, "linked:issue").await,
        ]
    };

    // When the body is edited to close the issue, and then back
    let before = linked().await;
    created(
        &alice
            .call_json(
                Method::PATCH,
                path,
                &json!({"body": format!("(closes GH-{issue})")}),
            )
            .await,
    );
    let closing = linked().await;
    created(
        &alice
            .call_json(
                Method::PATCH,
                path,
                &json!({"body": format!("see #{issue}")}),
            )
            .await,
    );
    let after = linked().await;

    // Then only the closing body links the two
    assert_eq!(before, [Vec::<i64>::new(), Vec::new()]);
    assert_eq!(closing, [vec![issue], vec![1]]);
    assert_eq!(after, [Vec::<i64>::new(), Vec::new()]);
}

#[tokio::test]
async fn a_rest_linked_qualifier_finds_only_the_item_type_that_its_value_does_not_name() {
    // Given pull request 1 of acme/public with no closing reference, then an issue that it
    // closes and another issue
    let server = server().await;
    let alice = GoGithub::new(&server).with_token(ALICE_TOKEN);
    let search = async |query: &str| {
        let mut found = rest_numbers(&alice, &format!("q=repo:acme/public+{query}")).await;
        found.sort_unstable();
        found
    };
    let unlinked_pulls = [
        search("-linked:issue").await,
        search("type:pr+-linked:pr").await,
    ];
    let issues = public_issues(&alice, ["Bug".to_owned(), "Idea".to_owned()]).await;
    let linked = issues[0];
    created(
        &alice
            .call_json(
                Method::PATCH,
                "repos/acme/public/pulls/1",
                &json!({"body": format!("Fixes #{linked}")}),
            )
            .await,
    );
    let mut unlinked = search("is:issue").await;
    unlinked.retain(|&number| number != linked);
    assert!(unlinked.contains(&issues[1]));

    let mut found = Vec::new();
    for query in [
        "linked:pr",
        "-linked:pr",
        "linked:issue",
        "-linked:issue",
        "linked:pr+-linked:pr",
        "-linked:pr+linked:pr",
        "type:pr+linked:pr",
        "type:pr+-linked:pr",
        "linked:pr+linked:zzz",
        "linked:zzz+-linked:pr",
        "type:+linked:pr",
        "type:+linked:issue",
        "type:+type:pr+linked:pr",
    ] {
        // When alice searches by the links through REST
        found.push(search(query).await);
    }
    let mut refused = Vec::new();
    for query in ["linked:issue+linked:pr", "is:pr+linked:pr", "linked:zzz"] {
        let answer = alice
            .get(&format!("search/issues?q=repo:acme/public+{query}"))
            .await;
        refused.push(answer.status);
    }

    // Then each finds what live jquery/jquery searches found: the issues with a closing
    // reference for linked:pr, the pull requests with one for linked:issue, and with
    // type:pr the pull requests for either value, beside an empty type: both, the last
    // positive linked: with a known value deciding, else the negated one, and a refusal when
    // no value is known or the value names the type kept
    assert_eq!(unlinked_pulls, [vec![1], vec![1]]);
    assert_eq!(
        found,
        [
            vec![linked],
            unlinked.clone(),
            vec![1],
            Vec::new(),
            vec![linked],
            vec![linked],
            vec![1],
            Vec::new(),
            vec![linked],
            unlinked,
            vec![1, linked],
            vec![1, linked],
            vec![1],
        ]
    );
    assert_eq!(refused, [StatusCode::UNPROCESSABLE_ENTITY; 3]);
}

#[tokio::test]
async fn a_linked_qualifier_finds_an_issue_that_a_body_names_by_repository_in_any_case_or_url() {
    // Given an issue of acme/public, and its URL with the repository in other cases
    let server = server().await;
    let alice = GoGithub::new(&server).with_token(ALICE_TOKEN);
    let issue = created(
        &alice
            .post("repos/acme/public/issues", &json!({"title": "Bug"}))
            .await,
    );
    let number = issue["number"].as_i64().unwrap_or_default();
    let url = issue["html_url"]
        .as_str()
        .unwrap_or_default()
        .replace("/acme/public/", "/Acme/PUBLIC/");
    let linked_by = async |body: String| {
        created(
            &alice
                .call_json(
                    Method::PATCH,
                    "repos/acme/public/pulls/1",
                    &json!({"body": body}),
                )
                .await,
        );
        numbers(&alice, "linked:pr").await
    };

    // When the pull request body closes it by name, by URL, and by its number in another
    // repository
    let by_name = linked_by(format!("Fixes ACME/Public#{number}")).await;
    let by_url = linked_by(format!("fixes {url}")).await;
    let elsewhere = linked_by(format!("Fixes acme/private#{number}")).await;

    // Then the name and the URL link the issue, and the other repository does not
    assert_eq!(by_name, [number]);
    assert_eq!(by_url, [number]);
    assert_eq!(elsewhere, Vec::<i64>::new());
}

#[tokio::test]
async fn a_sha_finds_a_pull_request_by_an_older_commit_of_its_own_but_not_by_a_base_commit() {
    // Given a pull request of feature, two commits past the commit where it left main, on main
    // one commit past that commit
    let mut builder = TestServer::builder().frame(hubdouble_api::register_all);
    for mut entry in fixture::seed() {
        if entry["id"].as_i64() == Some(fixture::PUBLIC_REPO_ID)
            && let Some(commits) = entry["commits"].as_array_mut()
        {
            commits.push(json!({"branch": "feature", "message": "extend the feature",
                                "files": {"src/more.txt": "more\n"}}));
            commits.push(json!({"branch": "main", "message": "move main",
                                "files": {"main.txt": "main\n"}}));
        }
        builder = builder.entry(entry);
    }
    let server = builder.start().await;
    let alice = GoGithub::new(&server).with_token(ALICE_TOKEN);
    let number = created(
        &alice
            .post(
                "repos/acme/public/pulls",
                &json!({"title": "Feature", "head": "feature", "base": "main"}),
            )
            .await,
    )["number"]
        .as_i64()
        .unwrap_or_default();
    let commits = alice
        .get(&format!("repos/acme/public/pulls/{number}/commits"))
        .await
        .json();
    let sha = |at: &Value| at.as_str().unwrap_or_default()[..7].to_owned();
    let (first, head) = (sha(&commits[0]["sha"]), sha(&commits[1]["sha"]));
    let base = sha(&commits[0]["parents"][0]["sha"]);
    let none = Vec::<i64>::new();
    for (text, expected) in [
        (first.clone(), vec![number]),
        (head, vec![number]),
        (base, none.clone()),
        (format!("{first} in:xyz"), none),
    ] {
        // When the SHA is searched in acme/public
        let found = numbers(&alice, &text).await;

        // Then each commit of the pull request finds it, a commit of its base does not, and
        // neither does a search with in:, as live cli/cli searches of pull request commits show
        assert_eq!(found, expected, "{text}");
    }
}

#[tokio::test]
async fn a_sort_by_one_reaction_kind_follows_its_order_and_puts_issues_without_it_last() {
    let server = server().await;
    let alice = GoGithub::new(&server).with_token(ALICE_TOKEN);
    for (word, content, key) in [
        ("quokka", ReactionContent::ThumbsUp, "reactions-%2B1"),
        ("wombat", ReactionContent::Rocket, "reactions-rocket"),
        ("numbat", ReactionContent::Eyes, "reactions-eyes"),
    ] {
        // Given three issues of the word in acme/public with two, one and no reactions of
        // the kind
        let titles = ["two", "one", "none"].map(|count| format!("{word} {count}"));
        let issues = public_issues(&alice, titles).await;
        let [two, one, none] = issues[..] else {
            panic!("three issues: {issues:?}");
        };
        react(
            &server,
            &[
                (two, ALICE_ID, content),
                (two, fixture::BOB_ID, content),
                (one, ALICE_ID, content),
            ],
        );

        let mut found = Vec::new();
        for search in [
            format!("q={word}+repo:acme/public&sort={key}&order=asc"),
            format!("q={word}+repo:acme/public&sort={key}&order=desc"),
            format!("q={word}+repo:acme/public&sort=reactions&order=asc"),
            format!("q={word}+repo:acme/public+sort:{key}-asc"),
        ] {
            // When alice searches those issues through REST with that sort
            found.push(rest_numbers(&alice, &search).await);
        }

        // Then a sort by the kind follows the asked order and puts the issue without it last,
        // and a sort by all reactions puts it first in ascending order, as live searches of
        // jquery/jquery gave
        assert_eq!(
            found,
            [
                vec![one, two, none],
                vec![two, one, none],
                vec![none, one, two],
                vec![one, two, none],
            ],
            "{key}"
        );
    }
}

#[tokio::test]
async fn the_ties_of_a_count_sort_follow_creation_time_not_the_order_of_their_ids() {
    // Given three issues of one word in acme/public without comments or reactions, the first
    // made the newest and the last the oldest
    let server = server().await;
    let alice = GoGithub::new(&server).with_token(ALICE_TOKEN);
    let titles = ["potoroo newest", "potoroo middle", "potoroo oldest"].map(String::from);
    let issues = public_issues(&alice, titles).await;
    let [newest, middle, oldest] = issues[..] else {
        panic!("three issues: {issues:?}");
    };
    server
        .server
        .services()
        .store
        .update_quiet(|tx| {
            for (number, age) in [(newest, 0), (middle, 1), (oldest, 2)] {
                let mut issue = tx
                    .table::<Issues>()
                    .in_repo(fixture::PUBLIC_REPO_ID)
                    .find(|i| i.number == number)
                    .map_or_else(|| panic!("issue {number}"), |i| (**i).clone());
                issue.created_at = Timestamp(Timestamp::SEED.0 - age * 60);
                tx.table_mut::<Issues>().replace(issue)?;
            }
            Ok(())
        })
        .unwrap();

    let mut found = Vec::new();
    for search in [
        "q=potoroo+repo:acme/public&sort=comments&order=desc",
        "q=potoroo+repo:acme/public&sort=reactions&order=asc",
        "q=potoroo+repo:acme/public+sort:interactions-desc",
        "q=potoroo+repo:acme/public+sort:comments-desc+sort:reactions-rocket-desc",
        "q=potoroo+repo:acme/public+sort:comments-asc+sort:reactions-desc",
    ] {
        // When alice searches them with a sort that ties them all
        found.push(rest_numbers(&alice, search).await);
    }

    // Then the newest comes first in a descending sort and the oldest first in an ascending
    // one, as docs/fidelity.md states for ties, whatever the order of their ids
    let descending = vec![newest, middle, oldest];
    let ascending = vec![oldest, middle, newest];
    assert_eq!(
        found,
        [
            descending.clone(),
            ascending.clone(),
            descending.clone(),
            descending,
            ascending,
        ]
    );
}

#[tokio::test]
async fn each_later_sort_qualifier_orders_the_ties_of_those_before_it() {
    // Given three issues of one word in acme/public, created in turn: one with a rocket, one
    // with eyes and one with no reaction
    let server = server().await;
    let alice = GoGithub::new(&server).with_token(ALICE_TOKEN);
    let titles = ["bilby rocket", "bilby eyes", "bilby none"].map(String::from);
    let issues = public_issues(&alice, titles).await;
    let [rocket, eyes, none] = issues[..] else {
        panic!("three issues: {issues:?}");
    };
    react(
        &server,
        &[
            (rocket, ALICE_ID, ReactionContent::Rocket),
            (eyes, ALICE_ID, ReactionContent::Eyes),
        ],
    );

    let mut found = Vec::new();
    for search in [
        "q=bilby+repo:acme/public+sort:reactions-rocket-desc+sort:reactions-eyes-desc",
        "q=bilby+repo:acme/public+sort:reactions-eyes-desc+sort:reactions-rocket-desc",
        "q=bilby+repo:acme/public+sort:foo-desc+sort:reactions-rocket-desc",
        "q=bilby+repo:acme/public+sort:reactions-rocket-asc+sort:reactions-rocket-desc",
        "q=bilby+repo:acme/public+sort:reactions-rocket-desc+sort:reactions-rocket-asc+sort:reactions-eyes-desc",
        "q=bilby+repo:acme/public+-sort:reactions-eyes-desc+sort:reactions-rocket-desc",
        "q=bilby+repo:acme/public+sort:reactions-rocket-desc+-sort:reactions-eyes-desc",
        "q=bilby+repo:acme/public+sort:reactions-rocket-desc&sort=reactions-eyes&order=desc",
        "q=bilby+repo:acme/public+sort:reactions-eyes-desc+sort:reactions-rocket-desc&sort=reactions-eyes&order=desc",
        "q=bilby+repo:acme/public+sort:reactions-eyes-desc+sort:reactions-rocket-desc&sort=foo",
        "q=bilby+repo:acme/public+sort:reactions-rocket-desc,reactions-eyes-desc",
        "q=bilby+repo:acme/public+sort:reactions-eyes-desc,reactions-rocket-desc",
        "q=bilby+repo:acme/public+sort:foo,,reactions-eyes-desc",
        "q=bilby+repo:acme/public+-sort:reactions-eyes-desc,reactions-rocket-desc+sort:reactions-rocket-desc",
        "q=bilby+repo:acme/public+sort:reactions-eyes-desc,reactions-rocket-desc+sort:interactions-asc",
        "q=bilby+repo:acme/public+sort:%22reactions-eyes-desc,reactions-rocket-desc%22",
        "q=bilby+repo:acme/public+sort:reactions-rocket-desc,%22reactions-eyes-desc%22",
        "q=bilby+repo:acme/public+sort:%22reactions-eyes-desc%22,reactions-rocket-desc",
        "q=bilby+repo:acme/public+sort:%22reactions-rocket-desc,%20reactions-eyes-desc%22",
        "q=bilby+repo:acme/public+sort:%22reactions-eyes-desc%20,%09reactions-rocket-desc%22",
        "q=bilby+repo:acme/public+sort:%22reactions-eyes-desc,%0A%0B%0C%0Dreactions-rocket-desc%22",
        "q=bilby+repo:acme/public+sort:%22reactions-eyes-desc,%C2%A0reactions-rocket-desc%22",
        "q=bilby+repo:acme/public+sort:%22reactions-eyes-desc%C2%A0,reactions-rocket-desc%22",
        "q=bilby+repo:acme/public+sort:%22reactions-eyes-desc,%00reactions-rocket-desc%22",
    ] {
        // When alice searches those issues through REST with those sorts
        found.push(rest_numbers(&alice, search).await);
    }

    // Then the first valid qualifier orders the issues and the next one orders its ties, each
    // key of a comma list, quoted or not, counts in its place as one more qualifier, a quoted
    // list counts as the same list with the ASCII spaces, tabs and line breaks around its keys
    // left out, while a no-break space or a NUL makes its key unknown, an unknown or empty
    // value, a repeated key and a negated qualifier add no key, a valid REST `sort` replaces
    // every qualifier, also the ones that order the ties, and an unknown one keeps them, as
    // live searches of jquery/jquery gave, and the ties left follow the first key's order
    assert_eq!(
        found,
        [
            vec![rocket, eyes, none],
            vec![eyes, rocket, none],
            vec![rocket, none, eyes],
            vec![rocket, eyes, none],
            vec![rocket, eyes, none],
            vec![rocket, none, eyes],
            vec![rocket, none, eyes],
            vec![eyes, none, rocket],
            vec![eyes, none, rocket],
            vec![eyes, rocket, none],
            vec![rocket, eyes, none],
            vec![eyes, rocket, none],
            vec![eyes, none, rocket],
            vec![rocket, none, eyes],
            vec![eyes, rocket, none],
            vec![eyes, rocket, none],
            vec![rocket, eyes, none],
            vec![eyes, rocket, none],
            vec![rocket, eyes, none],
            vec![eyes, rocket, none],
            vec![eyes, rocket, none],
            vec![eyes, none, rocket],
            vec![rocket, none, eyes],
            vec![eyes, none, rocket],
        ]
    );
}
