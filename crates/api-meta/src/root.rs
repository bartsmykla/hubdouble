use hubdouble_model::ApiError;
use hubdouble_rest::{API_VERSIONS, Ctx, Reply};
use serde::Serialize;

const WITHOUT_REMOVED_LINKS: &str = "2026-03-10";

#[derive(Serialize)]
#[expect(clippy::struct_field_names, reason = "the names are GitHub's keys")]
struct Root {
    current_user_url: String,
    current_user_authorizations_html_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    authorizations_url: Option<String>,
    code_search_url: String,
    commit_search_url: String,
    emails_url: String,
    emojis_url: String,
    events_url: String,
    feeds_url: String,
    followers_url: String,
    following_url: String,
    gists_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hub_url: Option<String>,
    issue_search_url: String,
    issues_url: String,
    keys_url: String,
    label_search_url: String,
    notifications_url: String,
    organization_url: String,
    organization_repositories_url: String,
    organization_teams_url: String,
    public_gists_url: String,
    rate_limit_url: String,
    repository_url: String,
    repository_search_url: String,
    current_user_repositories_url: String,
    starred_url: String,
    starred_gists_url: String,
    topic_search_url: String,
    user_url: String,
    user_organizations_url: String,
    user_repositories_url: String,
    user_search_url: String,
}

pub(crate) fn root(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let urls = ctx.urls();
    let api = |rest: &str| format!("{}{rest}", urls.api);
    let before_removal = ctx.header("x-github-api-version") != Some(WITHOUT_REMOVED_LINKS);
    Reply::json(&Root {
        current_user_url: api("/user"),
        current_user_authorizations_html_url: format!(
            "{}/settings/connections/applications{{/client_id}}",
            urls.web
        ),
        authorizations_url: before_removal.then(|| api("/authorizations")),
        code_search_url: api("/search/code?q={query}{&page,per_page,sort,order}"),
        commit_search_url: api("/search/commits?q={query}{&page,per_page,sort,order}"),
        emails_url: api("/user/emails"),
        emojis_url: api("/emojis"),
        events_url: api("/events"),
        feeds_url: api("/feeds"),
        followers_url: api("/user/followers"),
        following_url: api("/user/following{/target}"),
        gists_url: api("/gists{/gist_id}"),
        hub_url: before_removal.then(|| api("/hub")),
        issue_search_url: api("/search/issues?q={query}{&page,per_page,sort,order}"),
        issues_url: api("/issues"),
        keys_url: api("/user/keys"),
        label_search_url: api(
            "/search/labels?q={query}&repository_id={repository_id}{&page,per_page}",
        ),
        notifications_url: api("/notifications"),
        organization_url: api("/orgs/{org}"),
        organization_repositories_url: api("/orgs/{org}/repos{?type,page,per_page,sort}"),
        organization_teams_url: api("/orgs/{org}/teams"),
        public_gists_url: api("/gists/public"),
        rate_limit_url: api("/rate_limit"),
        repository_url: api("/repos/{owner}/{repo}"),
        repository_search_url: api("/search/repositories?q={query}{&page,per_page,sort,order}"),
        current_user_repositories_url: api("/user/repos{?type,page,per_page,sort}"),
        starred_url: api("/user/starred{/owner}{/repo}"),
        starred_gists_url: api("/gists/starred"),
        topic_search_url: api("/search/topics?q={query}{&page,per_page}"),
        user_url: api("/users/{user}"),
        user_organizations_url: api("/user/orgs"),
        user_repositories_url: api("/users/{user}/repos{?type,page,per_page,sort}"),
        user_search_url: api("/search/users?q={query}{&page,per_page,sort,order}"),
    })
}

pub(crate) fn versions(_: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let newest_first: Vec<&str> = API_VERSIONS.iter().rev().copied().collect();
    Reply::json(&newest_first)
}
