use hubdouble_model::Timestamp;
use serde::{Deserialize, Serialize};

/// Lifecycle state governing whether an issue group or issue is considered open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleStatus {
    #[default]
    Open,
    Closed,
    Ignored,
    Snoozed,
}

impl LifecycleStatus {
    #[must_use]
    pub fn parse(text: &str) -> Option<LifecycleStatus> {
        match text.trim().to_ascii_lowercase().as_str() {
            "open" => Some(LifecycleStatus::Open),
            "closed" | "resolved" => Some(LifecycleStatus::Closed),
            "ignored" => Some(LifecycleStatus::Ignored),
            "snoozed" => Some(LifecycleStatus::Snoozed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthClient {
    pub client_id: String,
    pub client_secret: String,
    pub token_ttl_seconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedToken {
    pub token: String,
    pub client_id: String,
    pub issued_at: Timestamp,
    pub expires_at: Option<Timestamp>,
    pub revoked: bool,
    pub owner_seeded: bool,
}

impl IssuedToken {
    #[must_use]
    pub fn is_active(&self, now: Timestamp) -> bool {
        !self.revoked && self.expires_at.is_none_or(|exp| now < exp)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeRepo {
    pub id: i64,
    pub name: String,
    pub project: String,
    pub provider: String,
    pub url: String,
    pub branch: String,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IssueGroup {
    pub id: i64,
    pub code_repo_id: i64,
    pub title: String,
    pub description: String,
    pub kind: String,
    pub severity: String,
    pub severity_score: f64,
    pub group_status: String,
    pub status: LifecycleStatus,
    pub how_to_fix: String,
    pub related_cve_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub id: i64,
    pub group_id: i64,
    pub code_repo_id: i64,
    pub code_repo_branch_name: String,
    pub status: LifecycleStatus,
    pub affected_file: Option<String>,
    pub affected_package: Option<String>,
    pub start_line: Option<i64>,
    pub cve_id: Option<String>,
    pub installed_version: Option<String>,
    pub patched_versions: Vec<String>,
    pub exploitability: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct CodeRepoView<'a> {
    pub id: i64,
    pub name: &'a str,
    pub project: &'a str,
    pub provider: &'a str,
    pub url: &'a str,
    pub branch: &'a str,
}

impl<'a> From<&'a CodeRepo> for CodeRepoView<'a> {
    fn from(r: &'a CodeRepo) -> CodeRepoView<'a> {
        CodeRepoView {
            id: r.id,
            name: &r.name,
            project: &r.project,
            provider: &r.provider,
            url: &r.url,
            branch: &r.branch,
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct IssueGroupView<'a> {
    pub id: i64,
    pub title: &'a str,
    pub description: &'a str,
    #[serde(rename = "type")]
    pub kind: &'a str,
    pub severity: &'a str,
    pub severity_score: f64,
    pub group_status: &'a str,
    pub how_to_fix: &'a str,
    pub related_cve_ids: &'a [String],
}

impl<'a> From<&'a IssueGroup> for IssueGroupView<'a> {
    fn from(g: &'a IssueGroup) -> IssueGroupView<'a> {
        IssueGroupView {
            id: g.id,
            title: &g.title,
            description: &g.description,
            kind: &g.kind,
            severity: &g.severity,
            severity_score: g.severity_score,
            group_status: &g.group_status,
            how_to_fix: &g.how_to_fix,
            related_cve_ids: &g.related_cve_ids,
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct IssueView<'a> {
    pub id: i64,
    pub group_id: i64,
    pub code_repo_id: i64,
    pub code_repo_branch_name: &'a str,
    pub affected_file: Option<&'a str>,
    pub affected_package: Option<&'a str>,
    pub start_line: Option<i64>,
    pub cve_id: Option<&'a str>,
    pub installed_version: Option<&'a str>,
    pub patched_versions: &'a [String],
    pub exploitability: Option<&'a str>,
}

impl<'a> From<&'a Issue> for IssueView<'a> {
    fn from(i: &'a Issue) -> IssueView<'a> {
        IssueView {
            id: i.id,
            group_id: i.group_id,
            code_repo_id: i.code_repo_id,
            code_repo_branch_name: &i.code_repo_branch_name,
            affected_file: i.affected_file.as_deref(),
            affected_package: i.affected_package.as_deref(),
            start_line: i.start_line,
            cve_id: i.cve_id.as_deref(),
            installed_version: i.installed_version.as_deref(),
            patched_versions: &i.patched_versions,
            exploitability: i.exploitability.as_deref(),
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct AdminRepoView<'a> {
    pub id: i64,
    pub name: &'a str,
    pub project: &'a str,
    pub provider: &'a str,
    pub url: &'a str,
    pub branch: &'a str,
    pub active: bool,
}

impl<'a> From<&'a CodeRepo> for AdminRepoView<'a> {
    fn from(r: &'a CodeRepo) -> AdminRepoView<'a> {
        AdminRepoView {
            id: r.id,
            name: &r.name,
            project: &r.project,
            provider: &r.provider,
            url: &r.url,
            branch: &r.branch,
            active: r.active,
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct AdminIssueGroupView<'a> {
    pub id: i64,
    pub code_repo_id: i64,
    pub title: &'a str,
    pub description: &'a str,
    #[serde(rename = "type")]
    pub kind: &'a str,
    pub severity: &'a str,
    pub severity_score: f64,
    pub group_status: &'a str,
    pub status: LifecycleStatus,
    pub how_to_fix: &'a str,
    pub related_cve_ids: &'a [String],
}

impl<'a> From<&'a IssueGroup> for AdminIssueGroupView<'a> {
    fn from(g: &'a IssueGroup) -> AdminIssueGroupView<'a> {
        AdminIssueGroupView {
            id: g.id,
            code_repo_id: g.code_repo_id,
            title: &g.title,
            description: &g.description,
            kind: &g.kind,
            severity: &g.severity,
            severity_score: g.severity_score,
            group_status: &g.group_status,
            status: g.status,
            how_to_fix: &g.how_to_fix,
            related_cve_ids: &g.related_cve_ids,
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct AdminIssueView<'a> {
    pub id: i64,
    pub group_id: i64,
    pub code_repo_id: i64,
    pub code_repo_branch_name: &'a str,
    pub status: LifecycleStatus,
    pub affected_file: Option<&'a str>,
    pub affected_package: Option<&'a str>,
    pub start_line: Option<i64>,
    pub cve_id: Option<&'a str>,
    pub installed_version: Option<&'a str>,
    pub patched_versions: &'a [String],
    pub exploitability: Option<&'a str>,
}

impl<'a> From<&'a Issue> for AdminIssueView<'a> {
    fn from(i: &'a Issue) -> AdminIssueView<'a> {
        AdminIssueView {
            id: i.id,
            group_id: i.group_id,
            code_repo_id: i.code_repo_id,
            code_repo_branch_name: &i.code_repo_branch_name,
            status: i.status,
            affected_file: i.affected_file.as_deref(),
            affected_package: i.affected_package.as_deref(),
            start_line: i.start_line,
            cve_id: i.cve_id.as_deref(),
            installed_version: i.installed_version.as_deref(),
            patched_versions: &i.patched_versions,
            exploitability: i.exploitability.as_deref(),
        }
    }
}

#[must_use]
pub(crate) fn default_severity_score(severity: &str) -> f64 {
    match severity.trim().to_ascii_lowercase().as_str() {
        "critical" => 95.0,
        "high" => 80.0,
        "medium" => 55.0,
        "low" => 25.0,
        _ => 0.0,
    }
}
