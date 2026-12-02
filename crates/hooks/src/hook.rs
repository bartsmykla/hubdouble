use hubdouble_model::Timestamp;
use hubdouble_render::Urls;
use hubdouble_store::{Accounts, Entity, Repos, Rows, Tx};
use serde_json::{Map, Value, json};

/// The repository or organization a webhook belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookOwner {
    Repo(i64),
    Org(i64),
}

impl HookOwner {
    #[must_use]
    pub fn id(self) -> i64 {
        match self {
            HookOwner::Repo(id) | HookOwner::Org(id) => id,
        }
    }

    /// The `X-GitHub-Hook-Installation-Target-Type` of the deliveries.
    #[must_use]
    pub fn target_type(self) -> &'static str {
        match self {
            HookOwner::Repo(_) => "repository",
            HookOwner::Org(_) => "organization",
        }
    }

    /// Whether a webhook of this owner may get `event`: a repository webhook never gets an event
    /// that GitHub's docs make available to organizations and not to repositories.
    #[must_use]
    pub fn offers(self, event: &str) -> bool {
        matches!(self, HookOwner::Org(_)) || !ORGANIZATION_EVENTS.contains(&event)
    }
}

/// The [`EVENTS`] whose "Availability" in GitHub's "Webhook events and payloads" docs lists
/// Organizations and not Repositories. Every other event of [`EVENTS`] lists both.
pub(crate) const ORGANIZATION_EVENTS: [&str; 9] = [
    "custom_property",
    "membership",
    "org_block",
    "organization",
    "personal_access_token_request",
    "projects_v2",
    "projects_v2_item",
    "projects_v2_status_update",
    "team",
];

/// How a webhook's body is sent: `application/json`, or `application/x-www-form-urlencoded`
/// with the JSON in a `payload` parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentType {
    Json,
    Form,
}

impl ContentType {
    #[must_use]
    pub fn parse(s: &str) -> Option<ContentType> {
        match s {
            "json" => Some(ContentType::Json),
            "form" => Some(ContentType::Form),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ContentType::Json => "json",
            ContentType::Form => "form",
        }
    }
}

/// A repository or organization webhook. Its ID comes from the global ID sequence, so it never
/// equals an App's ID, and its deliveries are logged under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hook {
    pub id: i64,
    pub owner: HookOwner,
    pub url: String,
    pub content_type: ContentType,
    pub secret: Option<String>,
    pub insecure_ssl: bool,
    /// The subscribed events; `*` subscribes to every event.
    pub events: Vec<String>,
    pub active: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl Hook {
    /// Whether the hook gets `event`: its owner offers it and the hook subscribes to it or to `*`.
    #[must_use]
    pub fn subscribes(&self, event: &str) -> bool {
        self.owner.offers(event) && self.events.iter().any(|e| e == "*" || e == event)
    }

    /// GitHub's `webhook-config`: the secret shows as `********` when it is set.
    #[must_use]
    pub fn config(&self) -> Value {
        let mut config = json!({
            "content_type": self.content_type.as_str(),
            "insecure_ssl": if self.insecure_ssl { "1" } else { "0" },
            "url": self.url,
        });
        if self.secret.as_deref().is_some_and(|s| !s.is_empty()) {
            config["secret"] = json!("********");
        }
        config
    }

    /// The API path of the hook, `repos/{owner}/{repo}/hooks/{id}` or `orgs/{org}/hooks/{id}`;
    /// `None` when its repository or organization is gone.
    #[must_use]
    pub fn path(&self, tx: &Tx) -> Option<String> {
        let accounts = tx.table::<Accounts>();
        match self.owner {
            HookOwner::Repo(id) => {
                let repo = tx.table::<Repos>().get(id)?;
                let owner = accounts.get(repo.owner_id)?;
                Some(format!(
                    "repos/{}/{}/hooks/{}",
                    owner.login, repo.name, self.id
                ))
            }
            HookOwner::Org(id) => Some(format!(
                "orgs/{}/hooks/{}",
                accounts.get(id)?.login,
                self.id
            )),
        }
    }

    /// [`Hook::render_at`] with the API origin and no API prefix, as delivery payloads link it.
    #[must_use]
    pub fn render(&self, tx: &Tx) -> Option<Value> {
        self.render_at(tx, &Urls::new(tx.config(), ""))
    }

    /// GitHub's `hook` for a repository webhook and `org-hook` for an organization webhook, its
    /// links under `urls.api`.
    #[must_use]
    pub fn render_at(&self, tx: &Tx, urls: &Urls) -> Option<Value> {
        let url = format!("{}/{}", urls.api, self.path(tx)?);
        let mut hook = json!({
            "id": self.id,
            "name": "web",
            "active": self.active,
            "events": self.events,
            "config": self.config(),
            "updated_at": self.updated_at,
            "created_at": self.created_at,
            "url": url,
            "ping_url": format!("{url}/pings"),
            "deliveries_url": format!("{url}/deliveries"),
        });
        match self.owner {
            HookOwner::Repo(_) => {
                hook["type"] = json!("Repository");
                hook["test_url"] = json!(format!("{url}/test"));
                hook["last_response"] = self.last_response(tx);
            }
            HookOwner::Org(_) => hook["type"] = json!("Organization"),
        }
        Some(hook)
    }

    /// GitHub's `hook-response` of the hook's latest logged delivery attempt, past any `Queue
    /// full` record that was never sent, even after the log dropped it: `unused` before any,
    /// `active` after a `2xx`, and `misconfigured` with the attempt's status otherwise.
    fn last_response(&self, tx: &Tx) -> Value {
        let Some(d) = tx.try_table::<LastResponses>().and_then(|t| t.get(self.id)) else {
            return unused_response();
        };
        let code = (d.status_code != 0).then_some(d.status_code);
        let status = if (200..300).contains(&d.status_code) {
            "active"
        } else {
            "misconfigured"
        };
        json!({"code": code, "status": status, "message": d.status})
    }
}

/// The event names a repository or organization webhook may subscribe to, sorted: the
/// `x-webhooks` events of the pinned `OpenAPI` description that GitHub's docs make available to
/// repositories or organizations, and `*`.
pub const EVENTS: [&str; 64] = [
    "*",
    "branch_protection_configuration",
    "branch_protection_rule",
    "check_run",
    "check_suite",
    "code_scanning_alert",
    "commit_comment",
    "create",
    "custom_property",
    "custom_property_values",
    "delete",
    "dependabot_alert",
    "deploy_key",
    "deployment",
    "deployment_status",
    "discussion",
    "discussion_comment",
    "fork",
    "gollum",
    "issue_comment",
    "issue_dependencies",
    "issue_relates_to",
    "issues",
    "label",
    "member",
    "membership",
    "meta",
    "milestone",
    "org_block",
    "organization",
    "package",
    "page_build",
    "personal_access_token_request",
    "project",
    "project_card",
    "project_column",
    "projects_v2",
    "projects_v2_item",
    "projects_v2_status_update",
    "public",
    "pull_request",
    "pull_request_review",
    "pull_request_review_comment",
    "pull_request_review_thread",
    "push",
    "registry_package",
    "release",
    "repository",
    "repository_advisory",
    "repository_import",
    "repository_ruleset",
    "repository_vulnerability_alert",
    "secret_scanning_alert",
    "secret_scanning_alert_location",
    "secret_scanning_scan",
    "security_and_analysis",
    "star",
    "status",
    "sub_issues",
    "team",
    "team_add",
    "watch",
    "workflow_job",
    "workflow_run",
];

pub(crate) fn unused_response() -> Value {
    json!({"code": null, "status": "unused", "message": null})
}

/// Whether a webhook may subscribe to `name`.
#[must_use]
pub fn is_event(name: &str) -> bool {
    EVENTS.binary_search(&name).is_ok()
}

/// The repository and organization webhooks; a hook's parent is its repository or organization.
pub type Hooks = Rows<Hook>;

/// The parts of an App's webhook configuration that the frozen [`hubdouble_model::Webhook`]
/// does not hold. An App without a row sends `json` and verifies SSL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppHookConfig {
    pub app_id: i64,
    pub content_type: ContentType,
    pub insecure_ssl: bool,
}

impl AppHookConfig {
    /// The configuration of an App without a row.
    #[must_use]
    pub fn default_for(app_id: i64) -> AppHookConfig {
        AppHookConfig {
            app_id,
            content_type: ContentType::Json,
            insecure_ssl: false,
        }
    }

    /// The App's row, or [`AppHookConfig::default_for`] when it has none or the table is not
    /// registered.
    #[must_use]
    pub fn of(tx: &Tx, app_id: i64) -> AppHookConfig {
        tx.try_table::<AppHookConfigs>()
            .and_then(|t| t.get(app_id))
            .map_or_else(|| AppHookConfig::default_for(app_id), |c| **c)
    }

    /// GitHub's `webhook-config` of an App's `webhook`: the secret shows as `********` when it
    /// is set.
    #[must_use]
    pub fn render(&self, webhook: Option<&hubdouble_model::Webhook>) -> Value {
        let mut config = json!({
            "content_type": self.content_type.as_str(),
            "insecure_ssl": if self.insecure_ssl { "1" } else { "0" },
        });
        if let Some(hook) = webhook {
            if !hook.url.is_empty() {
                config["url"] = json!(hook.url);
            }
            if hook.secret.as_deref().is_some_and(|s| !s.is_empty()) {
                config["secret"] = json!("********");
            }
        }
        config
    }
}

/// One [`AppHookConfig`] per App, keyed by the App ID. Deliveries and the `ping` read it only
/// when it is registered.
pub type AppHookConfigs = Rows<AppHookConfig>;

impl Entity for AppHookConfig {
    fn id(&self) -> i64 {
        self.app_id
    }
}

/// The payload of a repository's latest `push`, before its `repository` and `sender` are
/// rendered, kept for the push test of its hooks.
#[derive(Debug, Clone, PartialEq)]
pub struct LatestPush {
    pub repo_id: i64,
    pub sender_id: i64,
    pub payload: Map<String, Value>,
}

/// One [`LatestPush`] per repository, keyed by the repository ID. `emit` fills it only when the
/// table is registered.
pub type LatestPushes = Rows<LatestPush>;

impl Entity for LatestPush {
    fn id(&self) -> i64 {
        self.repo_id
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
}

/// The latest logged delivery attempt of a repository or organization webhook that was sent,
/// kept apart from its delivery log so a hook that was used never shows `unused` again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastResponse {
    pub hook_id: i64,
    pub status_code: i64,
    pub status: String,
}

/// One [`LastResponse`] per webhook, keyed by the hook ID. Like the delivery log it stays over a
/// reset while its hook does; deleting a hook removes its row.
pub type LastResponses = Rows<LastResponse>;

impl Entity for LastResponse {
    fn id(&self) -> i64 {
        self.hook_id
    }
    fn keep_on_reset(&self) -> bool {
        true
    }
}

impl Entity for Hook {
    fn id(&self) -> i64 {
        self.id
    }
    fn repo_id(&self) -> Option<i64> {
        match self.owner {
            HookOwner::Repo(id) => Some(id),
            HookOwner::Org(_) => None,
        }
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.owner.id())
    }
}
