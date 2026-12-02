use hubdouble_testkit::{Answer, GoGithub, TestServer, fixture};
use serde_json::{Value, json};

const WITHOUT_REPO_SCOPE: &str = "ghp_alice_without_repo";
const ALICE_PUBLIC_ID: i64 = 3101;
const ALICE_SECRET_ID: i64 = 3102;
const SSO_SECRET_ID: i64 = 3103;

async fn start() -> TestServer {
    TestServer::builder()
        .frame(hubdouble_api::register_all)
        .fixture()
        .entry(
            json!({"kind": "token", "user": fixture::ALICE, "token": WITHOUT_REPO_SCOPE,
                   "scopes": ["user"]}),
        )
        .entry(
            json!({"kind": "repository", "id": ALICE_PUBLIC_ID, "owner": fixture::ALICE,
                   "name": "notes", "visibility": "public", "has_issues": true,
                   "files": {"README.md": "# notes\n"}}),
        )
        .entry(
            json!({"kind": "repository", "id": ALICE_SECRET_ID, "owner": fixture::ALICE,
                   "name": "secret", "visibility": "private", "has_issues": true,
                   "files": {"README.md": "# secret\n"}}),
        )
        .entry(
            json!({"kind": "repository", "id": SSO_SECRET_ID, "owner": fixture::SSO_ORG,
                   "name": "vault", "visibility": "private",
                   "files": {"README.md": "# vault\n"}}),
        )
        .start()
        .await
}

fn with(server: &TestServer, token: &str) -> GoGithub {
    GoGithub::new(server).with_token(token)
}

fn body(answer: &Answer, status: u16, what: &str) -> Value {
    assert_eq!(
        answer.status.as_u16(),
        status,
        "{what}: {}",
        String::from_utf8_lossy(&answer.body)
    );
    answer.json()
}

fn contexts(answer: &Answer) -> Vec<(String, String)> {
    let card = body(answer, 200, "hovercard");
    card["contexts"]
        .as_array()
        .unwrap_or_else(|| panic!("no contexts: {card}"))
        .iter()
        .map(|c| {
            (
                c["message"].as_str().unwrap_or_default().to_owned(),
                c["octicon"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

fn context(message: &str, octicon: &str) -> (String, String) {
    (message.to_owned(), octicon.to_owned())
}

async fn open_issue(client: &GoGithub, repo: &str, title: &str) -> i64 {
    let path = format!("repos/{repo}/issues");
    let answer = client.post(&path, &json!({ "title": title })).await;
    body(&answer, 201, "issue")["id"]
        .as_i64()
        .unwrap_or_else(|| panic!("no issue id"))
}

#[tokio::test]
async fn the_hovercard_names_the_owner_of_a_repository() {
    // Given alice owns a public and a private repository, and bob sees only the public one
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);
    let bob = with(&server, fixture::BOB_TOKEN);
    let card = |id: i64| format!("users/alice/hovercard?subject_type=repository&subject_id={id}");

    // When bob reads her hovercard without a subject, and for each repository
    let plain = bob.get("users/alice/hovercard").await;
    let public = bob.get(&card(ALICE_PUBLIC_ID)).await;
    let hidden = bob.get(&card(ALICE_SECRET_ID)).await;

    // Then the public repository adds the context of live `users/octocat/hovercard` for
    // Spoon-Knife (2026-12-02), and the repository that bob cannot see is 404, as live
    // GitHub answers an ID that `GET /repositories/{id}` does not show
    assert_eq!(contexts(&plain), []);
    assert_eq!(contexts(&public), [context("Owns this repository", "repo")]);
    assert_eq!(hidden.status.as_u16(), 404);

    // And alice sees her private one, and a repository that another account owns adds nothing
    let own = alice.get(&card(ALICE_SECRET_ID)).await;
    assert_eq!(contexts(&own), [context("Owns this repository", "repo")]);
    let other = bob
        .get(&format!(
            "users/bob/hovercard?subject_type=repository&subject_id={ALICE_PUBLIC_ID}"
        ))
        .await;
    assert_eq!(contexts(&other), []);
}

#[tokio::test]
async fn the_hovercard_names_the_author_of_an_issue_and_their_first_one() {
    // Given alice opens an issue in her notes, then two in acme/public, and bob opens one in
    // acme/public and then one in alice/notes
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);
    let bob = with(&server, fixture::BOB_TOKEN);
    let ever = open_issue(&alice, "alice/notes", "ever").await;
    let in_org = open_issue(&alice, "acme/public", "first in acme").await;
    let again = open_issue(&alice, "acme/public", "again").await;
    let bobs = open_issue(&bob, "acme/public", "bob's").await;
    let in_repo = open_issue(&bob, "alice/notes", "bob's in notes").await;
    let card = |login: &str, id: i64| {
        format!("users/{login}/hovercard?subject_type=issue&subject_id={id}")
    };

    // When bob reads the hovercards of each author for each issue
    let on_ever = bob.get(&card("alice", ever)).await;
    let on_org = bob.get(&card("alice", in_org)).await;
    let on_again = bob.get(&card("alice", again)).await;
    let on_bobs = bob.get(&card("alice", bobs)).await;
    let on_repo = bob.get(&card("bob", in_repo)).await;

    // Then each carries the suffix that live GitHub writes (2026-12-02): `their first ever`
    // (`users/oscarmd26` on issue subject 6752077085), `their first in @cli` for an
    // organization (`users/sodahsu` on cli/cli issue 15217), `their first in
    // octocat/Spoon-Knife` for a repository of a user (`users/samsak123` on 6752191672), and
    // none for a later one (`users/babakks` on cli/cli issue 15070); another's issue has none
    assert_eq!(
        contexts(&on_ever),
        [context(
            "Opened this issue (their first ever)",
            "issue-opened"
        )]
    );
    assert_eq!(
        contexts(&on_org),
        [context(
            "Opened this issue (their first in @acme)",
            "issue-opened"
        )]
    );
    assert_eq!(
        contexts(&on_again),
        [context("Opened this issue", "issue-opened")]
    );
    assert_eq!(contexts(&on_bobs), []);
    assert_eq!(
        contexts(&on_repo),
        [context(
            "Opened this issue (their first in alice/notes)",
            "issue-opened"
        )]
    );
}

#[tokio::test]
async fn an_earlier_issue_that_the_caller_cannot_see_does_not_change_the_hovercard() {
    // Given alice opens an issue in acme/private and then one in acme/public; carol reads the
    // private repository and bob does not
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);
    let bob = with(&server, fixture::BOB_TOKEN);
    let carol = with(&server, fixture::CAROL_TOKEN);
    open_issue(&alice, "acme/private", "hidden").await;
    let public = open_issue(&alice, "acme/public", "shown").await;
    let card = format!("users/alice/hovercard?subject_type=issue&subject_id={public}");

    // When both read alice's hovercard for the public issue
    let for_bob = bob.get(&card).await;
    let for_carol = carol.get(&card).await;

    // Then bob learns nothing of the hidden issue, and carol, who sees it, gets no suffix
    assert_eq!(
        contexts(&for_bob),
        [context(
            "Opened this issue (their first ever)",
            "issue-opened"
        )]
    );
    assert_eq!(
        contexts(&for_carol),
        [context("Opened this issue", "issue-opened")]
    );
}

#[tokio::test]
async fn a_private_subject_of_an_organization_that_enforces_sso_needs_sso() {
    // Given a private repository of acme-sso, of which alice is an admin, and her classic
    // token that has not passed the organization's SSO
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);

    // When she reads her hovercard for that repository
    let answer = alice
        .get(&format!(
            "users/alice/hovercard?subject_type=repository&subject_id={SSO_SECRET_ID}"
        ))
        .await;

    // Then the organization's SSO refuses it, as for its other resources
    assert_eq!(answer.status.as_u16(), 403);
    assert!(
        answer.header("x-github-sso").starts_with("required; url="),
        "{:?}",
        answer.header("x-github-sso")
    );
}

#[tokio::test]
async fn the_hovercard_names_the_author_of_a_pull_request_by_either_id() {
    // Given alice opens an issue in acme/public and then a pull request from its feature
    // branch
    let server = start().await;
    let alice = with(&server, fixture::ALICE_TOKEN);
    let bob = with(&server, fixture::BOB_TOKEN);
    open_issue(&alice, "acme/public", "an issue first").await;
    let opened = alice
        .post(
            "repos/acme/public/pulls",
            &json!({"title": "feature", "head": "feature", "base": "main"}),
        )
        .await;
    let pull = body(&opened, 201, "pull");
    let pull_id = pull["id"].as_i64().unwrap_or_default();
    let number = pull["number"].as_i64().unwrap_or_default();
    let issue = bob.get(&format!("repos/acme/public/issues/{number}")).await;
    let issue_id = body(&issue, 200, "issue")["id"]
        .as_i64()
        .unwrap_or_default();

    // When bob reads her hovercard with the pull request's ID, with the ID of its issue as an
    // issue, and with the issue ID as a pull request
    let base = "users/alice/hovercard";
    let by_pull = bob
        .get(&format!(
            "{base}?subject_type=pull_request&subject_id={pull_id}"
        ))
        .await;
    let by_issue = bob
        .get(&format!("{base}?subject_type=issue&subject_id={issue_id}"))
        .await;
    let crossed = bob
        .get(&format!(
            "{base}?subject_type=pull_request&subject_id={issue_id}"
        ))
        .await;

    // Then the first two name the pull request as her first, which counts pull requests apart
    // from issues, as live `users/ArianPashae/hovercard` names pull request 5383003950 their
    // first in @cli and 5399803250 not (2026-12-02); live GitHub reads the issue ID of pull
    // request 15213 as that pull request, and answers that issue ID as a pull request ID 404
    let named = [context(
        "Opened this pull request (their first ever)",
        "git-pull-request",
    )];
    assert_eq!(contexts(&by_pull), named);
    assert_eq!(contexts(&by_issue), named);
    assert_eq!(crossed.status.as_u16(), 404);
}

#[tokio::test]
async fn a_hovercard_subject_that_is_incomplete_unknown_or_not_a_user_is_404() {
    // Given bob
    let server = start().await;
    let bob = with(&server, fixture::BOB_TOKEN);
    let base = "users/alice/hovercard";
    let public = fixture::PUBLIC_REPO_ID;

    // When he sends a type without an ID, an ID without a type, an unknown type, a type in
    // another case, an ID that is no number, an empty or negative ID and IDs that name nothing
    // of the type
    let type_alone = bob.get(&format!("{base}?subject_type=repository")).await;
    let failing = [
        format!("{base}?subject_id={public}"),
        format!("{base}?subject_type=bogus&subject_id={public}"),
        format!("{base}?subject_type=Repository&subject_id={public}"),
        format!("{base}?subject_type=repository&subject_id=abc"),
        format!("{base}?subject_type=repository&subject_id="),
        format!("{base}?subject_type=repository&subject_id=-{public}"),
        format!("{base}?subject_type=repository&subject_id=999999999"),
        format!(
            "{base}?subject_type=organization&subject_id={}",
            fixture::ALICE_ID
        ),
        format!("{base}?subject_type=issue&subject_id=999999999"),
        "users/acme/hovercard".to_owned(),
        "users/nobody-here/hovercard".to_owned(),
    ];

    // Then the type alone is ignored, and the rest are 404, as live GitHub answers each
    // (`users/octocat/hovercard`, `users/babakks/hovercard` and `users/github/hovercard`,
    // 2026-12-02)
    assert_eq!(contexts(&type_alone), []);
    for path in &failing {
        assert_eq!(bob.get(path).await.status.as_u16(), 404, "{path}");
    }

    // And an ID with a sign, space around it or text after it is read as its leading number,
    // as live `users/octocat/hovercard` reads `%2B1300192`, `%201300192` and `1300192x`
    // (2026-12-02)
    for id in [
        format!("%2B{ALICE_PUBLIC_ID}"),
        format!("%20{ALICE_PUBLIC_ID}"),
        format!("{ALICE_PUBLIC_ID}x"),
    ] {
        let path = format!("{base}?subject_type=repository&subject_id={id}");
        assert_eq!(
            contexts(&bob.get(&path).await),
            [context("Owns this repository", "repo")],
            "{path}"
        );
    }

    // And an organization subject answers without a context, and the ghost user has a card
    let org = bob
        .get(&format!(
            "{base}?subject_type=organization&subject_id={}",
            fixture::ORG_ID
        ))
        .await;
    assert_eq!(contexts(&org), []);
    assert_eq!(contexts(&bob.get("users/ghost/hovercard").await), []);
}

#[tokio::test]
async fn the_hovercard_needs_a_signed_in_caller_with_the_repo_scope() {
    // Given no credentials, and alice's classic token without `repo`
    let server = start().await;
    let anonymous = GoGithub::new(&server);
    let narrow = with(&server, WITHOUT_REPO_SCOPE);

    // When each reads a hovercard
    let unsigned = anonymous.get("users/alice/hovercard").await;
    let scoped = narrow.get("users/alice/hovercard").await;

    // Then the anonymous caller must sign in, as live GitHub answers (2026-12-02), and the
    // token is refused with the scope that the docs name
    assert_eq!(unsigned.status.as_u16(), 401);
    assert_eq!(scoped.status.as_u16(), 403);
    assert_eq!(scoped.header("x-accepted-oauth-scopes"), "repo");
}
