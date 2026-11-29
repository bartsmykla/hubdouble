use hubdouble_model::{self as m, Config, Timestamp, node_id};
use serde_json::{Value, json};

use crate::{Issue, OrganizationSimple, Repository, SimpleUser, Urls};

fn urls() -> Urls {
    let config = Config {
        base_url: "http://hubdouble:8000".to_owned(),
        web_url: "https://github.com".to_owned(),
        ..Config::default()
    };
    Urls::new(&config, "/api/v3")
}

fn owner() -> m::Account {
    m::Account {
        id: 962_416,
        node_id: node_id::entity(node_id::ORGANIZATION, 962_416),
        login: "octo-org".to_owned(),
        kind: m::AccountKind::Organization,
        name: None,
        email: None,
        company: None,
        blog: None,
        location: None,
        bio: None,
        twitter_username: None,
        description: None,
        site_admin: false,
        verified_email: true,
        sso_enforced: false,
        app_id: None,
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

fn repo() -> m::Repo {
    m::Repo {
        id: 7,
        node_id: node_id::entity(node_id::REPOSITORY, 7),
        owner_id: 962_416,
        name: "app".to_owned(),
        description: None,
        homepage: None,
        language: None,
        topics: Vec::new(),
        visibility: m::Visibility::Private,
        fork_of: None,
        default_branch: "main".to_owned(),
        archived: false,
        disabled: false,
        is_template: false,
        has_issues: true,
        has_projects: false,
        has_wiki: false,
        has_discussions: false,
        allow_merge_commit: true,
        allow_squash_merge: true,
        allow_rebase_merge: true,
        squash_merge_commit_title: hubdouble_model::SquashMergeCommitTitle::CommitOrPrTitle,
        squash_merge_commit_message: hubdouble_model::SquashMergeCommitMessage::CommitMessages,
        allow_auto_merge: false,
        delete_branch_on_merge: false,
        collaborators: Vec::new(),
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
        pushed_at: None,
    }
}

fn issue() -> m::Issue {
    m::Issue {
        id: 8,
        node_id: node_id::entity(node_id::ISSUE, 8),
        repo_id: 7,
        number: 1,
        title: "t".to_owned(),
        body: None,
        user_id: 962_416,
        state: m::IssueState::Open,
        state_reason: None,
        locked: false,
        active_lock_reason: None,
        label_ids: Vec::new(),
        assignee_ids: Vec::new(),
        closed_by: None,
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
        closed_at: None,
        last_edited_at: None,
        pull: None,
    }
}

#[test]
fn empty_lists_render_as_arrays_and_missing_values_as_null() {
    let urls = urls();
    let r: Value = serde_json::to_value(Repository::new(&urls, &repo(), &owner())).unwrap();
    assert_eq!(r["topics"], json!([]));
    assert_eq!(r["description"], Value::Null);
    assert_eq!(r["pushed_at"], Value::Null);
    assert_eq!(r["private"], json!(true));
    assert_eq!(r["created_at"], json!("2026-01-01T00:00:00Z"));

    let user = SimpleUser::new(&urls, &owner());
    let i: Value = serde_json::to_value(Issue::new(
        &urls,
        &issue(),
        "octo-org/app",
        Some(user),
        Vec::new(),
        Vec::new(),
    ))
    .unwrap();
    assert_eq!(i["labels"], json!([]));
    assert_eq!(i["assignees"], json!([]));
    assert_eq!(i["assignee"], Value::Null);
    assert_eq!(i["body"], Value::Null);
    assert_eq!(i["milestone"], Value::Null);
    assert_eq!(i["closed_at"], Value::Null);
    assert!(i.get("pull_request").is_none());
    assert_eq!(i["state"], json!("open"));
}

#[test]
fn api_links_use_the_base_url_and_resource_links_use_the_web_url() {
    let urls = urls();
    let r: Value = serde_json::to_value(Repository::new(&urls, &repo(), &owner())).unwrap();
    assert_eq!(
        r["url"],
        json!("http://hubdouble:8000/api/v3/repos/octo-org/app")
    );
    assert_eq!(r["html_url"], json!("https://github.com/octo-org/app"));
    assert_eq!(r["owner"]["type"], json!("Organization"));
    assert_eq!(
        r["owner"]["url"],
        json!("http://hubdouble:8000/api/v3/users/octo-org")
    );
}

#[test]
fn url_templates_extend_the_api_url_of_their_resource() {
    // Given a repository of octo-org, its owner, and octo-org as an organization
    let urls = urls();
    let r: Value = serde_json::to_value(Repository::new(&urls, &repo(), &owner())).unwrap();
    let org: Value = serde_json::to_value(OrganizationSimple::new(&urls, &owner())).unwrap();

    // Then each template is the resource's API URL and the tail GitHub writes
    let repo_api = "http://hubdouble:8000/api/v3/repos/octo-org/app";
    for (key, tail) in [
        ("archive_url", "/{archive_format}{/ref}"),
        ("assignees_url", "/assignees{/user}"),
        ("blobs_url", "/git/blobs{/sha}"),
        ("branches_url", "/branches{/branch}"),
        ("collaborators_url", "/collaborators{/collaborator}"),
        ("comments_url", "/comments{/number}"),
        ("commits_url", "/commits{/sha}"),
        ("compare_url", "/compare/{base}...{head}"),
        ("contents_url", "/contents/{+path}"),
        ("contributors_url", "/contributors"),
        ("deployments_url", "/deployments"),
        ("downloads_url", "/downloads"),
        ("events_url", "/events"),
        ("forks_url", "/forks"),
        ("git_commits_url", "/git/commits{/sha}"),
        ("git_refs_url", "/git/refs{/sha}"),
        ("git_tags_url", "/git/tags{/sha}"),
        ("hooks_url", "/hooks"),
        ("issue_comment_url", "/issues/comments{/number}"),
        ("issue_events_url", "/issues/events{/number}"),
        ("issues_url", "/issues{/number}"),
        ("keys_url", "/keys{/key_id}"),
        ("labels_url", "/labels{/name}"),
        ("languages_url", "/languages"),
        ("merges_url", "/merges"),
        ("milestones_url", "/milestones{/number}"),
        (
            "notifications_url",
            "/notifications{?since,all,participating}",
        ),
        ("pulls_url", "/pulls{/number}"),
        ("releases_url", "/releases{/id}"),
        ("stargazers_url", "/stargazers"),
        ("statuses_url", "/statuses/{sha}"),
        ("subscribers_url", "/subscribers"),
        ("subscription_url", "/subscription"),
        ("tags_url", "/tags"),
        ("teams_url", "/teams"),
        ("trees_url", "/git/trees{/sha}"),
    ] {
        assert_eq!(r[key], json!(format!("{repo_api}{tail}")), "{key}");
    }
    assert_eq!(r["git_url"], json!("git://github.com/octo-org/app.git"));
    assert_eq!(r["ssh_url"], json!("git@github.com:octo-org/app.git"));
    assert_eq!(r["clone_url"], json!("https://github.com/octo-org/app.git"));
    assert_eq!(r["svn_url"], json!("https://github.com/octo-org/app"));
    assert_eq!(r["mirror_url"], Value::Null);
    let user_api = "http://hubdouble:8000/api/v3/users/octo-org";
    for (key, tail) in [
        ("followers_url", "/followers"),
        ("following_url", "/following{/other_user}"),
        ("gists_url", "/gists{/gist_id}"),
        ("starred_url", "/starred{/owner}{/repo}"),
        ("subscriptions_url", "/subscriptions"),
        ("organizations_url", "/orgs"),
        ("repos_url", "/repos"),
        ("events_url", "/events{/privacy}"),
        ("received_events_url", "/received_events"),
    ] {
        assert_eq!(r["owner"][key], json!(format!("{user_api}{tail}")), "{key}");
    }
    let org_api = "http://hubdouble:8000/api/v3/orgs/octo-org";
    for (key, tail) in [
        ("repos_url", "/repos"),
        ("events_url", "/events"),
        ("hooks_url", "/hooks"),
        ("issues_url", "/issues"),
        ("members_url", "/members{/member}"),
        ("public_members_url", "/public_members{/member}"),
    ] {
        assert_eq!(org[key], json!(format!("{org_api}{tail}")), "{key}");
    }
}

#[test]
fn a_simple_user_names_its_name_and_email_only_when_it_has_them() {
    let urls = urls();
    let mut user = SimpleUser::new(&urls, &owner());
    let bare: Value = serde_json::to_value(&user).unwrap();
    user.name = Some("Octo Org".to_owned());
    user.email = Some("octo@example.com".to_owned());
    let named: Value = serde_json::to_value(&user).unwrap();

    assert!(bare.get("name").is_none());
    assert!(bare.get("email").is_none());
    assert_eq!(named["name"], json!("Octo Org"));
    assert_eq!(named["email"], json!("octo@example.com"));
}

#[test]
fn a_url_template_past_any_short_buffer_keeps_its_whole_url() {
    let base = format!("http://{}.example", "h".repeat(300));
    let config = Config {
        base_url: base.clone(),
        ..Config::default()
    };
    let urls = Urls::new(&config, "/api/v3");
    let user: Value = serde_json::to_value(SimpleUser::new(&urls, &owner())).unwrap();
    assert_eq!(
        user["followers_url"],
        json!(format!("{base}/api/v3/users/octo-org/followers"))
    );
}
