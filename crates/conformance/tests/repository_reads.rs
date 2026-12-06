use http::StatusCode;
use hubdouble_model::{Clock, Token, TokenKind};
use hubdouble_store::Tokens;
use hubdouble_testkit::fixture::{
    ALICE_ID, ALICE_TOKEN, APP_PUBLIC_KEY, BOB_TOKEN, CAROL_TOKEN, PRIVATE_REPO_ID, PUBLIC_REPO_ID,
    SSO_ORG_ID,
};
use hubdouble_testkit::{Answer, GoGithub, TestServer};
use serde_json::{Value, json};

const NOTES_REPO_ID: i64 = 3301;
const EMPTY_REPO_ID: i64 = 3302;
const OWNERS_TEAM_ID: i64 = 6301;
const CORE_TEAM_ID: i64 = 6302;
const OUTSIDE_APP_TOKEN: &str = "ghs_f04ce400000000000000000000000000000000";
const OUTSIDE_USER_TOKEN: &str = "ghu_f04ce400000000000000000000000000000000";

fn app_token(server: &TestServer, token: &str, kind: TokenKind, app: i64, installation: i64) {
    let now = server.clock.now();
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: token.to_owned(),
                kind,
                app_id: Some(app),
                installation_id: (kind == TokenKind::Installation).then_some(installation),
                user_id: (kind == TokenKind::User).then_some(ALICE_ID),
                repo_ids: None,
                permissions: std::collections::BTreeMap::new(),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: now,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("insert the token: {e:?}"));
}

async fn start(entries: Vec<Value>) -> TestServer {
    entries
        .into_iter()
        .fold(
            TestServer::builder()
                .frame(hubdouble_api::register_all)
                .fixture(),
            hubdouble_testkit::Builder::entry,
        )
        .start()
        .await
}

fn alice(server: &TestServer) -> GoGithub {
    GoGithub::new(server).with_token(ALICE_TOKEN)
}

fn names(answer: &Answer, member: &str) -> Vec<String> {
    answer
        .json()
        .as_array()
        .unwrap_or_else(|| panic!("{} {:?}", answer.status, answer.body))
        .iter()
        .map(|item| item[member].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn notes() -> Value {
    json!({"kind": "repository", "id": NOTES_REPO_ID, "owner": "alice", "name": "notes",
           "visibility": "public", "files": {"README.md": "# notes\n"},
           "collaborators": [{"login": "bob", "permission": "write"}],
           "tags": [{"name": "v1.2.0"}, {"name": "v1.10.0"}, {"name": "v1.9.0"},
                    {"name": "nightly"}, {"name": "service/s3/v0.1.0"},
                    {"name": "v1.10.0-rc1"}]})
}

#[tokio::test]
async fn languages_answer_the_seeded_bytes_with_the_most_bytes_first() {
    // Given a repository with seeded languages and one without
    let server = start(vec![json!({"kind": "repository_languages",
        "repository": "acme/public",
        "languages": {"Makefile": 4141, "Go": 9_513_862, "Shell": 106_585}})])
    .await;
    let client = GoGithub::new(&server);

    // When an anonymous caller reads both
    let seeded = client.get("repos/acme/public/languages").await;
    let repo = client.get("repos/acme/public").await;
    let hidden = client.get("repos/acme/private/languages").await;
    let none = alice(&server).get("repos/acme/private/languages").await;

    // Then the bytes come back in order, the top language is the repository's, and a
    // repository without languages answers an empty object
    assert_eq!(seeded.status, StatusCode::OK);
    assert_eq!(
        String::from_utf8_lossy(&seeded.body),
        r#"{"Go":9513862,"Shell":106585,"Makefile":4141}"#
    );
    assert_eq!(repo.json()["language"], json!("Go"));
    assert_eq!(hidden.status, StatusCode::NOT_FOUND);
    assert_eq!(none.json(), json!({}));
}

#[tokio::test]
async fn tags_list_newest_version_first_with_the_commit_each_peels_to() {
    // Given a repository with lightweight tags, and the fixture's annotated tag
    let server = start(vec![notes()]).await;
    let client = GoGithub::new(&server);

    // When
    let tags = client.get("repos/alice/notes/tags").await;
    let page = client.get("repos/alice/notes/tags?per_page=2&page=2").await;
    let last = client.get("repos/alice/notes/tags?per_page=2&page=3").await;
    let annotated = client.get("repos/acme/public/tags").await;
    let head = client.get("repos/acme/public/commits/main").await;

    // Then version numbers order the names, and each tag names its commit and archives
    assert_eq!(tags.status, StatusCode::OK);
    assert_eq!(
        names(&tags, "name"),
        [
            "v1.10.0",
            "v1.10.0-rc1",
            "v1.9.0",
            "v1.2.0",
            "service/s3/v0.1.0",
            "nightly"
        ]
    );
    assert_eq!(names(&page, "name"), ["v1.9.0", "v1.2.0"]);
    assert_eq!(names(&last, "name"), ["service/s3/v0.1.0", "nightly"]);
    assert!(
        last.json()[0]["zipball_url"]
            .as_str()
            .is_some_and(|url| url.ends_with("/zipball/refs/tags/service/s3/v0.1.0"))
    );
    assert!(
        page.header("link").contains(&format!(
            "/repositories/{NOTES_REPO_ID}/tags?per_page=2&page=1"
        )),
        "{}",
        page.header("link")
    );
    let tag = &annotated.json()[0];
    assert_eq!(tag["name"], json!("v1.0.0"));
    assert_eq!(tag["commit"]["sha"], head.json()["sha"]);
    assert!(
        tag["commit"]["url"]
            .as_str()
            .is_some_and(|url| url.ends_with(&format!(
                "/repos/acme/public/commits/{}",
                head.json()["sha"].as_str().unwrap_or_default()
            )))
    );
    assert!(
        tag["zipball_url"]
            .as_str()
            .is_some_and(|url| url.ends_with("/repos/acme/public/zipball/refs/tags/v1.0.0"))
    );
    assert!(
        tag["tarball_url"]
            .as_str()
            .is_some_and(|url| url.ends_with("/repos/acme/public/tarball/refs/tags/v1.0.0"))
    );
    assert_eq!(
        tag["node_id"],
        json!("MDM6UmVmMzAwMTpyZWZzL3RhZ3MvdjEuMC4w")
    );
}

#[tokio::test]
async fn teams_of_a_repository_list_each_team_with_its_permission() {
    // Given a team with admin on both repositories, its child team, a closed team that a
    // member is on, with admin, and a secret team without members, both with access to the
    // private one, a closed team with that member that reads the public one, and a
    // repository with a team where an outside collaborator is an admin
    let server = start(vec![
        json!({"kind": "team", "id": OWNERS_TEAM_ID, "org": "acme", "name": "Owners",
               "repositories": [{"repository": "acme/public", "permission": "admin"},
                                {"repository": "acme/private", "permission": "admin"}]}),
        json!({"kind": "team", "id": CORE_TEAM_ID, "org": "acme", "name": "Core",
               "parent": "owners"}),
        json!({"kind": "team", "org": "acme", "name": "Elsewhere",
               "members": [{"login": "bob"}],
               "repositories": [{"repository": "acme/private", "permission": "admin"}]}),
        json!({"kind": "team", "org": "acme", "name": "Hidden", "privacy": "secret",
               "repositories": [{"repository": "acme/private", "permission": "write"}]}),
        json!({"kind": "team", "org": "acme", "name": "Open",
               "members": [{"login": "bob"}],
               "repositories": [{"repository": "acme/public", "permission": "read"}]}),
        notes(),
        json!({"kind": "repository", "owner": "acme", "name": "shared", "visibility": "private",
               "files": {"README.md": "# shared\n"},
               "collaborators": [{"login": "carol", "permission": "admin"}]}),
        json!({"kind": "team", "org": "acme", "name": "Readers",
               "repositories": [{"repository": "acme/shared", "permission": "read"}]}),
    ])
    .await;
    let client = alice(&server);
    let teams_of = |token: &'static str, path: &'static str| {
        let client = GoGithub::new(&server).with_token(token);
        async move { client.get(path).await }
    };

    // When an owner of the org, a member with admin through a team, one with only read, an
    // outside collaborator with admin and one with only read ask for the teams
    let public = client.get("repos/acme/public/teams").await;
    let private = client.get("repos/acme/private/teams").await;
    let member = teams_of(BOB_TOKEN, "repos/acme/private/teams").await;
    let outsider = teams_of(CAROL_TOKEN, "repos/acme/shared/teams").await;
    let reader = teams_of(CAROL_TOKEN, "repos/acme/private/teams").await;
    let no_role = teams_of(CAROL_TOKEN, "repos/acme/public/teams").await;
    let through_team = teams_of(BOB_TOKEN, "repos/acme/public/teams").await;
    let personal = client.get("repos/alice/notes/teams").await;
    let anonymous = GoGithub::new(&server).get("repos/acme/public/teams").await;

    // Then a public repository lists only the team that holds it, a private one also the
    // child that inherits the access, an admin sees only the teams they may see, and a
    // user below admin gets 404 as live GitHub answers one with push access
    assert_eq!(public.status, StatusCode::OK, "{:?}", public.body);
    assert_eq!(names(&public, "slug"), ["owners", "open"]);
    assert_eq!(
        names(&private, "slug"),
        ["owners", "core", "elsewhere", "hidden"]
    );
    assert_eq!(
        names(&private, "permission"),
        ["admin", "admin", "admin", "push"]
    );
    assert_eq!(
        private.json()[3]["permissions"],
        json!({"pull": true, "triage": true, "push": true, "maintain": false, "admin": false})
    );
    assert_eq!(private.json()[3]["access_source"], json!("direct"));
    assert_eq!(private.json()[1]["parent"]["id"], json!(OWNERS_TEAM_ID));
    assert_eq!(names(&member, "slug"), ["owners", "core", "elsewhere"]);
    assert_eq!(outsider.status, StatusCode::OK);
    assert_eq!(outsider.json(), json!([]));
    assert_eq!(reader.status, StatusCode::NOT_FOUND);
    assert_eq!(no_role.status, StatusCode::NOT_FOUND);
    assert_eq!(through_team.status, StatusCode::NOT_FOUND);
    assert_eq!(personal.json(), json!([]));
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_team_40_levels_below_a_grant_lists_with_the_repository_and_its_members_see_it() {
    // Given far, which reads acme/private, and a chain of 40 teams below it whose deepest
    // team has bob as its member
    let mut entries = vec![json!({"kind": "team", "org": "acme", "name": "Far",
        "repositories": [{"repository": "acme/private", "permission": "read"}]})];
    let mut parent = String::from("far");
    for level in 1..=40 {
        let name = format!("level-{level}");
        let mut team = json!({"kind": "team", "org": "acme", "name": name, "parent": parent});
        if level == 40 {
            team["members"] = json!([{"login": "bob"}]);
        }
        entries.push(team);
        parent = name;
    }
    let server = start(entries).await;
    let bob = GoGithub::new(&server).with_token(BOB_TOKEN);

    // When alice lists the teams of acme/private and bob his organization repositories
    let teams = alice(&server)
        .get("repos/acme/private/teams?per_page=100")
        .await;
    let repos = bob
        .get("user/repos?affiliation=organization_member&per_page=100")
        .await;

    // Then the deepest team is listed and bob sees acme/private, as a child team inherits its
    // parent teams' access however deeply it nests
    assert!(
        names(&teams, "slug").contains(&"level-40".to_owned()),
        "{:?}",
        names(&teams, "slug")
    );
    assert!(
        names(&repos, "full_name").contains(&"acme/private".to_owned()),
        "{:?}",
        names(&repos, "full_name")
    );
}

#[tokio::test]
async fn contributors_count_the_commits_of_each_author_on_the_default_branch() {
    // Given a repository whose default branch has three commits by an account, two by another
    // account through its noreply address, one by an unknown address and one each by the
    // noreply address of an account that is gone and by two addresses of an organization, and
    // an empty one
    let by = |name: &str, email: &str| json!({"name": name, "email": email});
    let server = start(vec![
        json!({"kind": "repository", "id": NOTES_REPO_ID, "owner": "alice", "name": "notes",
               "visibility": "public",
               "commits": [
                   {"branch": "main", "message": "one", "files": {"a": "1\n"},
                    "author": by("Alice", "alice@example.com")},
                   {"branch": "main", "message": "two", "files": {"a": "2\n"},
                    "author": by("Alice", "ALICE@example.com")},
                   {"branch": "main", "message": "three", "files": {"a": "3\n"},
                    "author": by("Bob", "1002+bob@users.noreply.github.com")},
                   {"branch": "main", "message": "more", "files": {"a": "3a\n"},
                    "author": by("Alice", "alice@example.com")},
                   {"branch": "main", "message": "again", "files": {"a": "3b\n"},
                    "author": by("Bob", "1002+robert@users.noreply.github.com")},
                   {"branch": "main", "message": "four", "files": {"a": "4\n"},
                    "author": by("Stranger", "stranger@example.net")},
                   {"branch": "main", "message": "gone", "files": {"a": "6\n"},
                    "author": by("Gone", "999999+bob@users.noreply.github.com")},
                   {"branch": "main", "message": "org", "files": {"a": "7\n"},
                    "author": by("Acme", "2001+acme@users.noreply.github.com")},
                   {"branch": "main", "message": "org login", "files": {"a": "8\n"},
                    "author": by("Acme", "acme@users.noreply.github.com")},
                   {"branch": "side", "message": "five", "files": {"b": "5\n"},
                    "author": by("Stranger", "stranger@example.net")}]}),
        json!({"kind": "repository", "id": EMPTY_REPO_ID, "owner": "alice", "name": "empty",
               "visibility": "public"}),
    ])
    .await;
    let client = GoGithub::new(&server);

    // When
    let known = client.get("repos/alice/notes/contributors").await;
    let all = client.get("repos/alice/notes/contributors?anon=1").await;
    let empty = client.get("repos/alice/empty/contributors").await;

    // Then accounts come with their counts, most first, anonymous authors only when asked
    // for, and an empty repository has no content
    assert_eq!(known.status, StatusCode::OK, "{:?}", known.body);
    assert_eq!(names(&known, "login"), ["alice", "bob"]);
    assert_eq!(known.json()[0]["contributions"], json!(3));
    assert_eq!(known.json()[0]["id"], json!(ALICE_ID));
    assert_eq!(known.json()[1]["contributions"], json!(2));
    let org_login = &all.json()[2];
    assert_eq!(org_login["type"], json!("Anonymous"));
    assert_eq!(org_login["email"], json!("acme@users.noreply.github.com"));
    let org = &all.json()[3];
    assert_eq!(org["type"], json!("Anonymous"));
    assert_eq!(org["email"], json!("2001+acme@users.noreply.github.com"));
    let gone = &all.json()[4];
    assert_eq!(gone["type"], json!("Anonymous"));
    assert_eq!(gone["email"], json!("999999+bob@users.noreply.github.com"));
    let anonymous = &all.json()[5];
    assert_eq!(anonymous["type"], json!("Anonymous"));
    assert_eq!(anonymous["email"], json!("stranger@example.net"));
    assert_eq!(anonymous["name"], json!("Stranger"));
    assert_eq!(anonymous["contributions"], json!(1));
    assert_eq!(empty.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_users_repositories_list_only_the_public_ones_by_full_name() {
    // Given a user with two public repositories and a private one, who collaborates on another
    // and owns an organization with a public repository
    let server = start(vec![
        notes(),
        json!({"kind": "repository", "owner": "alice", "name": "Atlas", "visibility": "public"}),
        json!({"kind": "repository", "owner": "alice", "name": "diary", "visibility": "private"}),
        json!({"kind": "repository", "owner": "bob", "name": "shared", "visibility": "public",
               "collaborators": [{"login": "alice"}]}),
    ])
    .await;
    let client = GoGithub::new(&server);

    // When
    let owned = client.get("users/alice/repos").await;
    let owner_too = alice(&server).get("users/alice/repos?type=owner").await;
    let all = client
        .get("users/alice/repos?type=all&direction=desc")
        .await;
    let member = client.get("users/alice/repos?type=member").await;
    let page = client.get("users/alice/repos?per_page=1&page=2").await;
    let linked = client
        .get(&format!("user/{ALICE_ID}/repos?per_page=1&page=1"))
        .await;
    let signed = client.get(&format!("user/%2B{ALICE_ID}/repos")).await;
    let org = client.get("users/acme/repos").await;
    let nobody = client.get("users/nobody/repos").await;
    let ghost = client.get("users/ghost/repos").await;
    let ghost_by_id = client.get("user/10137/repos").await;

    // Then private repositories stay out, even for their owner, and GitHub's ghost user has
    // an empty list
    assert_eq!(owned.status, StatusCode::OK);
    assert_eq!(names(&owned, "full_name"), ["alice/Atlas", "alice/notes"]);
    assert_eq!(
        names(&owner_too, "full_name"),
        ["alice/Atlas", "alice/notes"]
    );
    assert_eq!(
        names(&all, "full_name"),
        ["bob/shared", "alice/notes", "alice/Atlas"]
    );
    assert_eq!(names(&member, "full_name"), ["bob/shared"]);
    assert_eq!(names(&page, "full_name"), ["alice/notes"]);
    assert!(
        page.header("link")
            .contains(&format!("/user/{ALICE_ID}/repos?per_page=1&page=1")),
        "{}",
        page.header("link")
    );
    assert_eq!(names(&linked, "full_name"), ["alice/Atlas"]);
    assert_eq!(signed.status, StatusCode::NOT_FOUND);
    assert_eq!(names(&org, "full_name"), ["acme/public"]);
    assert_eq!(nobody.status, StatusCode::NOT_FOUND);
    assert_eq!(ghost.status, StatusCode::OK);
    assert_eq!(ghost.json(), json!([]));
    assert_eq!(ghost_by_id.status, StatusCode::OK);
    assert_eq!(ghost_by_id.json(), json!([]));
}

#[tokio::test]
async fn public_repositories_list_by_id_after_since() {
    // Given
    let server = start(vec![notes()]).await;
    let client = GoGithub::new(&server);

    // When
    let all = client.get("repositories").await;
    let later = client
        .get(&format!("repositories?since={PUBLIC_REPO_ID}"))
        .await;
    let bad = client.get("repositories?since=abc").await;
    let past_the_last = client.get("repositories?since=9223372036854775807").await;

    // Then only public repositories are listed, in ID order, and since must be an integer
    assert_eq!(all.status, StatusCode::OK);
    let ids: Vec<Value> = all
        .json()
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| r["id"].clone())
        .collect();
    assert_eq!(ids, [json!(PUBLIC_REPO_ID), json!(NOTES_REPO_ID)]);
    assert!(!ids.contains(&json!(PRIVATE_REPO_ID)));
    assert!(
        all.header("link")
            .ends_with("/repositories{?since}>; rel=\"first\""),
        "{}",
        all.header("link")
    );
    assert_eq!(names(&later, "full_name"), ["alice/notes"]);
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(past_the_last.json(), json!([]));
}

#[tokio::test]
async fn a_full_page_of_public_repositories_links_to_the_next_by_the_last_id() {
    // Given 101 more public repositories
    let extra: Vec<Value> = (0..101)
        .map(|n| {
            json!({"kind": "repository", "id": 7000 + n, "owner": "alice",
                   "name": format!("r{n}"), "visibility": "public"})
        })
        .collect();
    let server = start(extra).await;

    // When
    let first = GoGithub::new(&server).get("repositories").await;
    let sized = GoGithub::new(&server)
        .get("repositories?since=1&per_page=1")
        .await;

    // Then the page holds 100 and names the last ID as the next since
    assert_eq!(first.json().as_array().map(Vec::len), Some(100));
    assert!(
        first
            .header("link")
            .contains("/repositories?since=7098>; rel=\"next\""),
        "{}",
        first.header("link")
    );
    assert_eq!(sized.json().as_array().map(Vec::len), Some(100));
    assert!(
        sized
            .header("link")
            .contains("/repositories?since=7098&per_page=1>; rel=\"next\""),
        "{}",
        sized.header("link")
    );
}

#[tokio::test]
async fn the_authenticated_users_repositories_filter_by_affiliation_visibility_and_type() {
    // Given a user who owns one repository, collaborates on another, and is an owner of an org
    let server = start(vec![
        notes(),
        json!({"kind": "repository", "owner": "bob", "name": "shared", "visibility": "private",
               "collaborators": [{"login": "alice"}]}),
        json!({"kind": "repository", "owner": "carol", "name": "unrelated",
               "visibility": "public"}),
    ])
    .await;
    let client = alice(&server);
    let get = |path: &'static str| {
        let client = client.clone();
        async move { client.get(path).await }
    };

    // When
    let all = get("user/repos").await;
    let owner = get("user/repos?affiliation=owner").await;
    let collaborator = get("user/repos?affiliation=collaborator").await;
    let org = get("user/repos?affiliation=organization_member&sort=created&direction=asc").await;
    let private = get("user/repos?visibility=private").await;
    let member = get("user/repos?type=member").await;
    let both = get("user/repos?type=owner&visibility=public").await;
    let bob = GoGithub::new(&server)
        .with_token(BOB_TOKEN)
        .get("user/repos")
        .await;
    let carol = GoGithub::new(&server)
        .with_token(CAROL_TOKEN)
        .get("user/repos?type=member")
        .await;
    let anonymous = GoGithub::new(&server).get("user/repos").await;

    // Then each filter keeps its repositories, by full name, with the caller's permissions
    assert_eq!(all.status, StatusCode::OK, "{:?}", all.body);
    assert_eq!(
        names(&all, "full_name"),
        ["acme/private", "acme/public", "alice/notes", "bob/shared"]
    );
    assert_eq!(all.json()[3]["permissions"]["push"], json!(true));
    assert_eq!(all.json()[3]["permissions"]["admin"], json!(false));
    assert_eq!(names(&owner, "full_name"), ["alice/notes"]);
    assert_eq!(names(&collaborator, "full_name"), ["bob/shared"]);
    assert_eq!(names(&org, "full_name"), ["acme/public", "acme/private"]);
    assert_eq!(names(&private, "full_name"), ["acme/private", "bob/shared"]);
    assert_eq!(names(&member, "full_name"), ["bob/shared"]);
    assert_eq!(both.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(names(&bob, "full_name"), ["alice/notes", "bob/shared"]);
    assert_eq!(names(&carol, "full_name"), ["acme/private"]);
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_member_who_is_also_a_collaborator_matches_both_affiliations() {
    // Given a member of the org who is a direct collaborator on two of its private
    // repositories, and on a team that holds one of them
    let server = start(vec![
        notes(),
        json!({"kind": "repository", "owner": "acme", "name": "extra", "visibility": "private",
               "collaborators": [{"login": "bob"}]}),
        json!({"kind": "repository", "owner": "acme", "name": "direct", "visibility": "private",
               "collaborators": [{"login": "bob"}]}),
        json!({"kind": "team", "org": "acme", "name": "Builders",
               "members": [{"login": "bob"}],
               "repositories": [{"repository": "acme/extra", "permission": "read"}]}),
    ])
    .await;
    let bob = GoGithub::new(&server).with_token(BOB_TOKEN);

    // When
    let collaborator = bob.get("user/repos?affiliation=collaborator").await;
    let member = bob.get("user/repos?affiliation=organization_member").await;
    let owner = bob.get("user/repos?affiliation=owner").await;

    // Then the one that the team holds is listed under both, the other only as a
    // collaboration, and neither as owned
    assert_eq!(
        names(&collaborator, "full_name"),
        ["acme/direct", "acme/extra", "alice/notes"]
    );
    assert_eq!(names(&member, "full_name"), ["acme/extra"]);
    assert_eq!(owner.json(), json!([]));
}

#[tokio::test]
async fn the_authenticated_users_repositories_ignore_since_and_before() {
    // Given repositories last updated at the seed time, 2026-01-01
    let server = start(vec![notes()]).await;
    let client = alice(&server);

    // When the list is asked for times that hold no repository, and for an unreadable time
    let since = client.get("user/repos?since=2099-01-01T00:00:00Z").await;
    let before = client.get("user/repos?before=2000-01-01T00:00:00Z").await;
    let both = client
        .get("user/repos?since=2026-06-01T00:00:00Z&before=2000-01-01T00:00:00Z&sort=updated&direction=desc")
        .await;
    let unreadable = client.get("user/repos?since=not-a-time").await;

    // Then every request lists every repository, as live GitHub does
    for answer in [&since, &before, &both, &unreadable] {
        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(names(answer, "full_name").len(), 3);
    }
}

#[tokio::test]
async fn repositories_behind_sso_are_left_out_and_named_in_the_sso_header() {
    // Given a private repository of an org that enforces SSO, and a token without it
    let server = start(vec![json!({
        "kind": "repository", "owner": "acme-sso", "name": "vault", "visibility": "private"
    })])
    .await;

    // When
    let listed = alice(&server).get("user/repos").await;
    let public = alice(&server).get("user/repos?visibility=public").await;

    // Then the list is partial and the header names the org, but not for a list that the
    // repository would not be in anyway
    assert_eq!(names(&public, "full_name"), ["acme/public"]);
    assert_eq!(public.header("x-github-sso"), "");
    assert_eq!(names(&listed, "full_name"), ["acme/private", "acme/public"]);
    assert_eq!(
        listed.header("x-github-sso"),
        format!("partial-results; organizations={SSO_ORG_ID}")
    );
}

#[tokio::test]
async fn access_through_a_team_of_the_upstream_org_counts_for_a_fork() {
    // Given a user's private fork of an org repository that a team of that org may read, and
    // an App with administration read that is installed on the user only
    let server = start(vec![
        json!({"kind": "repository", "owner": "alice", "name": "fork", "visibility": "private",
               "fork_of": "acme/private"}),
        json!({"kind": "team", "org": "acme", "name": "Builders",
               "members": [{"login": "bob"}],
               "repositories": [{"repository": "alice/fork", "permission": "read"}]}),
        json!({"kind": "app", "id": 4301, "slug": "forker", "owner": "alice",
               "public_key": APP_PUBLIC_KEY,
               "permissions": {"administration": "read", "metadata": "read"}, "events": []}),
        json!({"kind": "installation", "id": 5301, "app": "forker", "account": "alice"}),
    ])
    .await;
    app_token(
        &server,
        OUTSIDE_APP_TOKEN,
        TokenKind::Installation,
        4301,
        5301,
    );
    app_token(&server, OUTSIDE_USER_TOKEN, TokenKind::User, 4301, 5301);
    let bob = GoGithub::new(&server).with_token(BOB_TOKEN);

    // When a member of the team lists their repositories and asks for the teams of the fork,
    // and its owner and the App list the teams too
    let member = bob.get("user/repos?affiliation=organization_member").await;
    let below_admin = bob.get("repos/alice/fork/teams").await;
    let teams = alice(&server).get("repos/alice/fork/teams").await;
    let bot = bob.get("users/fixture-app%5Bbot%5D/repos").await;
    let outside_app = GoGithub::new(&server)
        .with_token(OUTSIDE_APP_TOKEN)
        .get("repos/alice/fork/teams")
        .await;
    let outside_user_token = GoGithub::new(&server)
        .with_token(OUTSIDE_USER_TOKEN)
        .get("repos/alice/fork/teams")
        .await;
    let added = server
        .admin(
            http::Method::PUT,
            "repository/alice/fork/collaborators/bob",
            Some(&json!({"permission": "read"})),
        )
        .await;
    let both = bob.get("user/repos?affiliation=organization_member").await;

    // Then the fork is theirs through the org, also once they collaborate on it directly, the
    // team is listed for the owner alone, a bot owns nothing, and neither token of the App sees a team of an
    // organization it is not installed on
    assert_eq!(names(&member, "full_name"), ["alice/fork"]);
    assert_eq!(below_admin.status, StatusCode::NOT_FOUND);
    assert_eq!(names(&teams, "slug"), ["builders"]);
    assert_eq!(outside_app.status, StatusCode::OK, "{:?}", outside_app.body);
    assert_eq!(outside_app.json(), json!([]));
    assert_eq!(outside_user_token.json(), json!([]));
    assert_eq!(added.status, StatusCode::NO_CONTENT);
    assert_eq!(names(&both, "full_name"), ["alice/fork"]);
    assert_eq!(bot.status, StatusCode::OK);
    assert_eq!(bot.json(), json!([]));
}

#[tokio::test]
async fn a_user_token_scoped_to_one_installation_sees_no_team_of_another() {
    // Given alice's fork of an acme repository that a team of acme may read, an App installed
    // on alice and on acme, and alice's user tokens of the App: one whole, and one scoped to
    // the installation on alice
    let server = start(vec![
        json!({"kind": "repository", "owner": "alice", "name": "fork", "visibility": "private",
               "fork_of": "acme/private"}),
        json!({"kind": "team", "org": "acme", "name": "Builders",
               "members": [{"login": "bob"}],
               "repositories": [{"repository": "alice/fork", "permission": "read"}]}),
        json!({"kind": "app", "id": 4301, "slug": "forker", "owner": "alice",
               "public_key": APP_PUBLIC_KEY,
               "permissions": {"administration": "read", "metadata": "read"}, "events": []}),
        json!({"kind": "installation", "id": 5301, "app": "forker", "account": "alice"}),
        json!({"kind": "installation", "id": 5302, "app": "forker", "account": "acme"}),
    ])
    .await;
    app_token(&server, OUTSIDE_USER_TOKEN, TokenKind::User, 4301, 5301);
    let scoped = "ghu_5c0bed00000000000000000000000000000000";
    let now = server.clock.now();
    server
        .server
        .services()
        .store
        .update(|tx| {
            let id = tx.next_id();
            tx.table_mut::<Tokens>().insert(Token {
                id,
                token: scoped.to_owned(),
                kind: TokenKind::User,
                app_id: Some(4301),
                installation_id: Some(5301),
                user_id: Some(ALICE_ID),
                repo_ids: None,
                permissions: std::collections::BTreeMap::from([
                    ("administration".to_owned(), hubdouble_model::Access::Read),
                    ("metadata".to_owned(), hubdouble_model::Access::Read),
                ]),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: now,
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("insert the scoped token: {e:?}"));

    // When both tokens list the teams of the fork
    let whole = GoGithub::new(&server)
        .with_token(OUTSIDE_USER_TOKEN)
        .get("repos/alice/fork/teams")
        .await;
    let narrow = GoGithub::new(&server)
        .with_token(scoped)
        .get("repos/alice/fork/teams")
        .await;

    // Then the whole token lists the team of acme, and the scoped one, which reaches only the
    // installation on alice, lists none
    assert_eq!(whole.status, StatusCode::OK, "{:?}", whole.body);
    assert_eq!(names(&whole, "slug"), ["builders"]);
    assert_eq!(narrow.status, StatusCode::OK, "{:?}", narrow.body);
    assert_eq!(narrow.json(), json!([]));
}

#[tokio::test]
async fn a_pre_release_tag_named_without_a_hyphen_comes_after_its_releases() {
    // Given tags as Go names them: releases, and candidates and a beta without a hyphen, and
    // tags of several families as OpenSSL names them
    let server = start(vec![
        json!({
            "kind": "repository", "owner": "alice", "name": "lang", "visibility": "public",
            "files": {"README.md": "# lang\n"},
            "tags": [{"name": "go1.20rc3"}, {"name": "go1.20"}, {"name": "go1.19beta1"},
                     {"name": "go1.20.14"}, {"name": "go1.20rc1"}, {"name": "go1.19rc2"},
                     {"name": "go1.21rc4"}, {"name": "go1.19"}]
        }),
        json!({
            "kind": "repository", "owner": "alice", "name": "ssl", "visibility": "public",
            "files": {"README.md": "# ssl\n"},
            "tags": [{"name": "OpenSSL_FIPS_1_0"}, {"name": "3.0-POST-CLANG-FORMAT-WEBKIT"},
                     {"name": "OpenSSL-engine-0_9_6-beta1"}, {"name": "openssl-3.0.0-beta2"},
                     {"name": "OpenSSL_1_1_1"}, {"name": "AFTER_COMPAQ_PATCH"},
                     {"name": "OpenSSL-engine-0_9_6d"}, {"name": "rsaref"},
                     {"name": "OpenSSL_0_9_1c"}, {"name": "OpenSSL-engine-0_9_6d-beta1"},
                     {"name": "openssl-3.0.0"}]
        }),
    ])
    .await;

    // When
    let tags = GoGithub::new(&server).get("repos/alice/lang/tags").await;
    let families = GoGithub::new(&server).get("repos/alice/ssl/tags").await;

    // Then the orders are those that live golang/go and openssl/openssl list
    assert_eq!(
        names(&tags, "name"),
        [
            "go1.21rc4",
            "go1.20.14",
            "go1.20",
            "go1.20rc3",
            "go1.20rc1",
            "go1.19",
            "go1.19rc2",
            "go1.19beta1"
        ]
    );
    assert_eq!(
        names(&families, "name"),
        [
            "rsaref",
            "openssl-3.0.0",
            "openssl-3.0.0-beta2",
            "OpenSSL-engine-0_9_6d-beta1",
            "OpenSSL-engine-0_9_6d",
            "OpenSSL-engine-0_9_6-beta1",
            "OpenSSL_1_1_1",
            "OpenSSL_0_9_1c",
            "OpenSSL_FIPS_1_0",
            "AFTER_COMPAQ_PATCH",
            "3.0-POST-CLANG-FORMAT-WEBKIT"
        ]
    );
}

#[tokio::test]
async fn a_pre_release_tag_comes_after_its_release_also_with_build_metadata() {
    // Given tags as k3s names them: a release and release candidates, each with build metadata
    let server = start(vec![json!({
        "kind": "repository", "owner": "alice", "name": "kube", "visibility": "public",
        "files": {"README.md": "# kube\n"},
        "tags": [{"name": "v1.37.2-rc2+k3s1"}, {"name": "v1.37.3-rc1+k3s1"},
                 {"name": "v1.37.2+k3s1"}, {"name": "v1.37.2-rc1+k3s1"}]
    })])
    .await;

    // When
    let tags = GoGithub::new(&server).get("repos/alice/kube/tags").await;

    // Then the order is the one that live k3s-io/k3s lists, and the plus sign stays in the URLs
    assert_eq!(
        names(&tags, "name"),
        [
            "v1.37.3-rc1+k3s1",
            "v1.37.2+k3s1",
            "v1.37.2-rc2+k3s1",
            "v1.37.2-rc1+k3s1"
        ]
    );
    assert!(
        tags.json()[1]["tarball_url"]
            .as_str()
            .is_some_and(|url| url.ends_with("/tarball/refs/tags/v1.37.2+k3s1"))
    );
}
