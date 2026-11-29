use hubdouble_model as m;
use serde::ser::SerializeStruct as _;
use serde::{Serialize, Serializer};

use crate::{SimpleUser, Urls, url};

/// The URL templates every repository shape carries. It serializes the other `*_url` fields
/// of GitHub's repository, such as `issues_url`, from `url`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoUrls {
    pub url: String,
    pub git_url: String,
    pub ssh_url: String,
    pub clone_url: String,
    pub mirror_url: Option<String>,
    pub svn_url: String,
}

enum Part {
    Tail(&'static str),
    Git,
    Ssh,
    Clone,
    Mirror,
    Svn,
}

const REPO_FIELDS: [(&str, Part); 41] = [
    ("archive_url", Part::Tail("/{archive_format}{/ref}")),
    ("assignees_url", Part::Tail("/assignees{/user}")),
    ("blobs_url", Part::Tail("/git/blobs{/sha}")),
    ("branches_url", Part::Tail("/branches{/branch}")),
    (
        "collaborators_url",
        Part::Tail("/collaborators{/collaborator}"),
    ),
    ("comments_url", Part::Tail("/comments{/number}")),
    ("commits_url", Part::Tail("/commits{/sha}")),
    ("compare_url", Part::Tail("/compare/{base}...{head}")),
    ("contents_url", Part::Tail("/contents/{+path}")),
    ("contributors_url", Part::Tail("/contributors")),
    ("deployments_url", Part::Tail("/deployments")),
    ("downloads_url", Part::Tail("/downloads")),
    ("events_url", Part::Tail("/events")),
    ("forks_url", Part::Tail("/forks")),
    ("git_commits_url", Part::Tail("/git/commits{/sha}")),
    ("git_refs_url", Part::Tail("/git/refs{/sha}")),
    ("git_tags_url", Part::Tail("/git/tags{/sha}")),
    ("git_url", Part::Git),
    ("issue_comment_url", Part::Tail("/issues/comments{/number}")),
    ("issue_events_url", Part::Tail("/issues/events{/number}")),
    ("issues_url", Part::Tail("/issues{/number}")),
    ("keys_url", Part::Tail("/keys{/key_id}")),
    ("labels_url", Part::Tail("/labels{/name}")),
    ("languages_url", Part::Tail("/languages")),
    ("merges_url", Part::Tail("/merges")),
    ("milestones_url", Part::Tail("/milestones{/number}")),
    (
        "notifications_url",
        Part::Tail("/notifications{?since,all,participating}"),
    ),
    ("pulls_url", Part::Tail("/pulls{/number}")),
    ("releases_url", Part::Tail("/releases{/id}")),
    ("ssh_url", Part::Ssh),
    ("stargazers_url", Part::Tail("/stargazers")),
    ("statuses_url", Part::Tail("/statuses/{sha}")),
    ("subscribers_url", Part::Tail("/subscribers")),
    ("subscription_url", Part::Tail("/subscription")),
    ("tags_url", Part::Tail("/tags")),
    ("teams_url", Part::Tail("/teams")),
    ("trees_url", Part::Tail("/git/trees{/sha}")),
    ("clone_url", Part::Clone),
    ("mirror_url", Part::Mirror),
    ("hooks_url", Part::Tail("/hooks")),
    ("svn_url", Part::Svn),
];

impl RepoUrls {
    #[must_use]
    pub fn new(urls: &Urls, full_name: &str) -> RepoUrls {
        let host = urls.web_host();
        RepoUrls {
            url: url!("{}/repos/{full_name}", urls.api),
            git_url: url!("git://{host}/{full_name}.git"),
            ssh_url: url!("git@{host}:{full_name}.git"),
            clone_url: url!("{}/{full_name}.git", urls.web),
            mirror_url: None,
            svn_url: url!("{}/{full_name}", urls.web),
        }
    }
}

impl Serialize for RepoUrls {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut out = s.serialize_struct("RepoUrls", 1 + REPO_FIELDS.len())?;
        out.serialize_field("url", &self.url)?;
        for (key, part) in &REPO_FIELDS {
            match part {
                Part::Tail(tail) => out.serialize_field(key, &crate::Joined(&self.url, tail))?,
                Part::Git => out.serialize_field(key, &self.git_url)?,
                Part::Ssh => out.serialize_field(key, &self.ssh_url)?,
                Part::Clone => out.serialize_field(key, &self.clone_url)?,
                Part::Mirror => out.serialize_field(key, &self.mirror_url)?,
                Part::Svn => out.serialize_field(key, &self.svn_url)?,
            }
        }
        out.end()
    }
}

/// The actor's role on a repository, in `permissions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the fields mirror GitHub's response schema"
)]
pub struct RepoPermissions {
    pub admin: bool,
    pub maintain: bool,
    pub push: bool,
    pub triage: bool,
    pub pull: bool,
}

impl RepoPermissions {
    #[must_use]
    pub fn of(role: m::RepoRole) -> RepoPermissions {
        RepoPermissions {
            admin: role >= m::RepoRole::Admin,
            maintain: role >= m::RepoRole::Maintain,
            push: role >= m::RepoRole::Write,
            triage: role >= m::RepoRole::Triage,
            pull: true,
        }
    }
}

/// GitHub's `repository`, also used where the schema asks for `minimal-repository` and in
/// webhook payloads.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the fields mirror GitHub's response schema"
)]
pub struct Repository {
    pub id: i64,
    pub node_id: String,
    pub name: String,
    pub full_name: String,
    pub owner: SimpleUser,
    pub private: bool,
    pub html_url: String,
    pub description: Option<String>,
    pub fork: bool,
    #[serde(flatten)]
    pub urls: RepoUrls,
    pub homepage: Option<String>,
    pub language: Option<String>,
    pub forks_count: i64,
    pub stargazers_count: i64,
    pub watchers_count: i64,
    pub size: i64,
    pub default_branch: String,
    pub open_issues_count: i64,
    pub is_template: bool,
    pub topics: Vec<String>,
    pub has_issues: bool,
    pub has_projects: bool,
    pub has_wiki: bool,
    pub has_pages: bool,
    pub has_downloads: bool,
    pub has_discussions: bool,
    pub archived: bool,
    pub disabled: bool,
    pub visibility: &'static str,
    pub pushed_at: Option<m::Timestamp>,
    pub created_at: Option<m::Timestamp>,
    pub updated_at: Option<m::Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<RepoPermissions>,
    pub allow_rebase_merge: bool,
    pub allow_squash_merge: bool,
    pub allow_auto_merge: bool,
    pub delete_branch_on_merge: bool,
    pub allow_merge_commit: bool,
    pub allow_forking: bool,
    pub web_commit_signoff_required: bool,
    pub license: Option<serde_json::Value>,
    pub forks: i64,
    pub open_issues: i64,
    pub watchers: i64,
    pub custom_properties: serde_json::Map<String, serde_json::Value>,
}

impl Repository {
    #[must_use]
    pub fn new(urls: &Urls, r: &m::Repo, owner: &m::Account) -> Repository {
        let full_name = url!("{}/{}", owner.login, r.name);
        Repository {
            id: r.id,
            node_id: r.node_id.clone(),
            name: r.name.clone(),
            owner: SimpleUser::new(urls, owner),
            private: r.is_private(),
            html_url: url!("{}/{full_name}", urls.web),
            description: r.description.clone(),
            fork: r.fork_of.is_some(),
            urls: RepoUrls::new(urls, &full_name),
            full_name,
            homepage: r.homepage.clone(),
            language: r.language.clone(),
            forks_count: 0,
            stargazers_count: 0,
            watchers_count: 0,
            size: 0,
            default_branch: r.default_branch.clone(),
            open_issues_count: 0,
            is_template: r.is_template,
            topics: r.topics.clone(),
            has_issues: r.has_issues,
            has_projects: r.has_projects,
            has_wiki: r.has_wiki,
            has_pages: false,
            has_downloads: true,
            has_discussions: r.has_discussions,
            archived: r.archived,
            disabled: r.disabled,
            visibility: r.visibility.as_str(),
            pushed_at: r.pushed_at,
            created_at: Some(r.created_at),
            updated_at: Some(r.updated_at),
            permissions: None,
            allow_rebase_merge: r.allow_rebase_merge,
            allow_squash_merge: r.allow_squash_merge,
            allow_auto_merge: r.allow_auto_merge,
            delete_branch_on_merge: r.delete_branch_on_merge,
            allow_merge_commit: r.allow_merge_commit,
            allow_forking: true,
            web_commit_signoff_required: false,
            license: None,
            forks: 0,
            open_issues: 0,
            watchers: 0,
            custom_properties: serde_json::Map::new(),
        }
    }
}
