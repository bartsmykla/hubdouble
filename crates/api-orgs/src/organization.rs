use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Arc;

use http::header::LINK;
use hubdouble_auth::{self as auth, Target};
use hubdouble_model::{
    Access, Account, AccountKind, ApiError, FieldError, MembershipState, Requirement, Timestamp,
};
use hubdouble_render::{OrganizationSimple, Urls};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Memberships, Repos, Table, Tx};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::members::{Viewer, app_holds, scoped, sso_passed, viewer};
use crate::rest::organization;
use crate::{MEMBER_LIST, ORGANIZATION, ORGANIZATION_WRITE, PublicMemberships};

pub fn register(rest: &mut Registry) {
    rest.handle("orgs/list", Requirement::public(), list);
    rest.handle("orgs/list-for-user", Requirement::public(), list_for_user);
    rest.handle("orgs/get", ORGANIZATION, get);
    rest.handle("orgs/update", ORGANIZATION_WRITE, update);
}

#[derive(Clone, Copy)]
enum Kind {
    Flag(bool),
    Text,
    Choice(&'static [&'static str], &'static str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tier {
    Public,
    Member,
    Owner,
}

fn shown(name: &str, tier: Tier, value: Value) -> Option<Value> {
    let owners = name.ends_with("_for_new_repositories") || name.starts_with("secret_scanning");
    let hidden_from_members = matches!(
        name,
        "billing_email" | "default_repository_permission" | "two_factor_requirement_enabled"
    );
    match tier {
        _ if name.starts_with("has_") => Some(value),
        Tier::Public => None,
        Tier::Member if owners => None,
        Tier::Member if hidden_from_members => Some(Value::Null),
        Tier::Member | Tier::Owner => Some(value),
    }
}

const SETTINGS: [(&str, Kind); 23] = [
    ("has_organization_projects", Kind::Flag(true)),
    ("has_repository_projects", Kind::Flag(true)),
    ("billing_email", Kind::Text),
    (
        "default_repository_permission",
        Kind::Choice(&["read", "write", "admin", "none"], "read"),
    ),
    ("members_can_create_repositories", Kind::Flag(true)),
    (
        "members_allowed_repository_creation_type",
        Kind::Choice(&["all", "private", "none"], "all"),
    ),
    ("members_can_create_public_repositories", Kind::Flag(true)),
    ("members_can_create_private_repositories", Kind::Flag(true)),
    (
        "members_can_create_internal_repositories",
        Kind::Flag(false),
    ),
    ("members_can_create_pages", Kind::Flag(true)),
    ("members_can_create_public_pages", Kind::Flag(true)),
    ("members_can_create_private_pages", Kind::Flag(true)),
    ("members_can_fork_private_repositories", Kind::Flag(false)),
    ("web_commit_signoff_required", Kind::Flag(false)),
    (
        "advanced_security_enabled_for_new_repositories",
        Kind::Flag(false),
    ),
    (
        "dependabot_alerts_enabled_for_new_repositories",
        Kind::Flag(false),
    ),
    (
        "dependabot_security_updates_enabled_for_new_repositories",
        Kind::Flag(false),
    ),
    (
        "dependency_graph_enabled_for_new_repositories",
        Kind::Flag(false),
    ),
    (
        "secret_scanning_enabled_for_new_repositories",
        Kind::Flag(false),
    ),
    (
        "secret_scanning_push_protection_enabled_for_new_repositories",
        Kind::Flag(false),
    ),
    (
        "secret_scanning_push_protection_custom_link_enabled",
        Kind::Flag(false),
    ),
    ("secret_scanning_push_protection_custom_link", Kind::Text),
    ("deploy_keys_enabled_for_repositories", Kind::Flag(false)),
];

const PROFILE: [&str; 7] = [
    "name",
    "company",
    "blog",
    "location",
    "email",
    "twitter_username",
    "description",
];

/// The settings of each organization that `PATCH /orgs/{org}` changed, by organization ID. A
/// setting that was never changed has GitHub's default for a new organization.
#[derive(Clone, Default)]
pub struct OrgSettings(BTreeMap<i64, Arc<BTreeMap<&'static str, Value>>>);

impl Table for OrgSettings {}

impl OrgSettings {
    /// Whether the organization has a changed setting.
    #[must_use]
    pub fn holds(&self, org_id: i64) -> bool {
        self.0.contains_key(&org_id)
    }

    pub(crate) fn forget(&mut self, org_id: i64) {
        self.0.remove(&org_id);
    }

    pub(crate) fn projects(&self, org_id: i64) -> (bool, bool) {
        let flag = |name| {
            self.value(org_id, name, Kind::Flag(true))
                .as_bool()
                .unwrap_or(true)
        };
        (
            flag("has_organization_projects"),
            flag("has_repository_projects"),
        )
    }

    fn value(&self, org_id: i64, name: &str, kind: Kind) -> Value {
        match self.0.get(&org_id).and_then(|changed| changed.get(name)) {
            Some(value) => value.clone(),
            None => match kind {
                Kind::Flag(flag) => Value::Bool(flag),
                Kind::Text => Value::Null,
                Kind::Choice(_, choice) => Value::String(choice.to_owned()),
            },
        }
    }
}

#[derive(Serialize)]
struct Plan {
    name: &'static str,
    space: u32,
    private_repos: u32,
    filled_seats: usize,
    seats: usize,
}

#[derive(Serialize)]
struct MemberView {
    total_private_repos: usize,
    owned_private_repos: usize,
    private_gists: Option<usize>,
    disk_usage: Option<usize>,
    collaborators: Option<usize>,
    default_repository_branch: &'static str,
}

const UNCHANGEABLE: [(&str, bool); 9] = [
    ("two_factor_requirement_enabled", false),
    ("members_can_create_teams", true),
    ("members_can_delete_repositories", true),
    ("members_can_delete_issues", false),
    ("members_can_change_repo_visibility", true),
    ("members_can_invite_outside_collaborators", true),
    ("members_can_view_dependency_insights", true),
    ("readers_can_create_discussions", true),
    ("display_commenter_full_name_setting_enabled", false),
];

const DESCRIPTION_LIMIT: usize = 160;
const CUSTOM_LINK_FLAG: &str = "secret_scanning_push_protection_custom_link_enabled";
const PUBLIC: &str = "members_can_create_public_repositories";
const PRIVATE: &str = "members_can_create_private_repositories";
const ALLOWED: &str = "members_allowed_repository_creation_type";

#[derive(Serialize)]
struct Organization<'a> {
    #[serde(flatten)]
    org: OrganizationSimple,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    company: Option<&'a str>,
    blog: Option<&'a str>,
    location: Option<&'a str>,
    email: Option<&'a str>,
    twitter_username: Option<&'a str>,
    is_verified: bool,
    public_repos: usize,
    public_gists: usize,
    followers: usize,
    following: usize,
    html_url: String,
    created_at: Timestamp,
    updated_at: Timestamp,
    archived_at: Option<Timestamp>,
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(flatten)]
    settings: BTreeMap<&'static str, Value>,
    #[serde(flatten)]
    private: Option<MemberView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<Plan>,
}

fn active_members(tx: &Tx, org: &Account) -> impl Iterator<Item = i64> {
    tx.table::<Memberships>()
        .children(org.id)
        .filter(|m| m.state == MembershipState::Active)
        .map(|m| m.user_id)
}

fn outside_collaborators(tx: &Tx, org: &Account) -> usize {
    let members: BTreeSet<i64> = active_members(tx, org).collect();
    let outside: BTreeSet<i64> = tx
        .table::<Repos>()
        .children(org.id)
        .filter(|r| r.is_private())
        .flat_map(|r| r.collaborators.iter().map(|c| c.user_id))
        .filter(|id| !members.contains(id))
        .collect();
    outside.len()
}

fn plan(tx: &Tx, org: &Account) -> Plan {
    let seats = active_members(tx, org).count();
    Plan {
        name: "free",
        space: 976_562_499,
        private_repos: 10_000,
        filled_seats: seats,
        seats,
    }
}

fn private(tx: &Tx, org: &Account, view: View) -> MemberView {
    let owner = view.tier == Tier::Owner;
    let repos = tx.table::<Repos>();
    let private_repos = repos.children(org.id).filter(|r| r.is_private()).count();
    MemberView {
        total_private_repos: private_repos,
        owned_private_repos: private_repos,
        private_gists: owner.then_some(0),
        disk_usage: owner.then_some(0),
        collaborators: owner.then(|| outside_collaborators(tx, org)),
        default_repository_branch: "main",
    }
}

#[derive(Clone, Copy)]
struct View {
    tier: Tier,
    plan: bool,
    custom_link_flag: bool,
}

fn render<'a>(tx: &Tx, urls: &Urls, org: &'a Account, view: View) -> Organization<'a> {
    let stored = tx.table::<OrgSettings>();
    let tier = view.tier;
    let unchangeable = UNCHANGEABLE
        .iter()
        .map(|(name, flag)| (*name, Value::Bool(*flag)));
    Organization {
        org: OrganizationSimple::new(urls, org),
        name: org.name.as_deref(),
        company: org.company.as_deref(),
        blog: org.blog.as_deref(),
        location: org.location.as_deref(),
        email: org.email.as_deref(),
        twitter_username: org.twitter_username.as_deref(),
        is_verified: false,
        public_repos: tx
            .table::<Repos>()
            .children(org.id)
            .filter(|r| !r.is_private())
            .count(),
        public_gists: 0,
        followers: 0,
        following: 0,
        html_url: format!("{}/{}", urls.web, org.login),
        created_at: org.created_at,
        updated_at: org.updated_at,
        archived_at: None,
        kind: "Organization",
        settings: SETTINGS
            .iter()
            .map(|(name, kind)| (*name, stored.value(org.id, name, *kind)))
            .chain(unchangeable)
            .filter(|(name, _)| view.custom_link_flag || *name != CUSTOM_LINK_FLAG)
            .filter_map(|(name, value)| Some((name, shown(name, tier, value)?)))
            .collect(),
        private: (tier != Tier::Public).then(|| private(tx, org, view)),
        plan: view.plan.then(|| plan(tx, org)),
    }
}

fn view(ctx: &Ctx<'_>, org: &Account) -> View {
    let administers = app_holds(ctx, org, "organization_administration", Access::Read);
    let reads_members = app_holds(ctx, org, "members", Access::Read);
    let role = if scoped(ctx) && sso_passed(ctx, org) {
        viewer(ctx, org)
    } else {
        Viewer::Outside
    };
    let tier = match role {
        Viewer::Owner if administers => Tier::Owner,
        Viewer::Owner | Viewer::Member if administers || reads_members => Tier::Member,
        _ => Tier::Public,
    };
    View {
        tier,
        plan: role != Viewer::Outside && app_holds(ctx, org, "organization_plan", Access::Read),
        custom_link_flag: ctx.header("x-github-api-version") != Some("2026-03-10"),
    }
}

fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let org = organization(tx, ctx.param("org")?)?;
    if !sso_passed(ctx, org) && viewer(ctx, org) != Viewer::Outside {
        auth::authorize_operation(tx, ctx.actor(), &MEMBER_LIST, Target::Org(org), true)?;
    }
    Ok(Reply::json(&render(tx, ctx.urls(), org, view(ctx, org)))?.modified(org.updated_at))
}

fn invalid(field: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "Organization".to_owned(),
        field: field.to_owned(),
        code: "invalid".to_owned(),
        message: None,
        value: None,
    })
}

fn text(name: &str, value: &Value) -> Result<Option<String>, ApiError> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        _ => Err(invalid(name)),
    }
}

fn setting(name: &str, kind: Kind, value: &Value) -> Result<(), ApiError> {
    let fits = match (kind, value) {
        (Kind::Flag(_), Value::Bool(_)) | (Kind::Text, Value::String(_) | Value::Null) => true,
        (Kind::Choice(choices, _), Value::String(choice)) => choices.contains(&choice.as_str()),
        _ => false,
    };
    if fits { Ok(()) } else { Err(invalid(name)) }
}

fn update(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let org = organization(ctx.tx(), ctx.param("org")?)?.clone();
    let body: Map<String, Value> = ctx.body()?;
    let mut updated = (*org).clone();
    for name in PROFILE {
        let Some(value) = body.get(name) else {
            continue;
        };
        let value = text(name, value)?;
        match name {
            "name" => updated.name = value,
            "company" => updated.company = value,
            "blog" => updated.blog = value,
            "location" => updated.location = value,
            "email" => updated.email = value,
            "twitter_username" => updated.twitter_username = value,
            _ => {
                if value
                    .as_deref()
                    .is_some_and(|text| text.chars().count() > DESCRIPTION_LIMIT)
                {
                    return Err(invalid(name));
                }
                updated.description = value;
            }
        }
    }
    let mut changed = ctx
        .tx()
        .table::<OrgSettings>()
        .0
        .get(&org.id)
        .map_or_default(|stored| (**stored).clone());
    for (name, kind) in SETTINGS {
        if let Some(value) = body.get(name) {
            setting(name, kind, value)?;
            changed.insert(name, value.clone());
        }
    }
    if let Some(allowed) = body.get(ALLOWED).and_then(Value::as_str) {
        let private = allowed != "none";
        changed.insert(PUBLIC, Value::Bool(allowed == "all"));
        changed.insert(PRIVATE, Value::Bool(private));
        changed.insert("members_can_create_repositories", Value::Bool(private));
    } else if body.contains_key(PUBLIC) || body.contains_key(PRIVATE) {
        let allows = |name| changed.get(name).and_then(Value::as_bool).unwrap_or(true);
        let allowed = match (allows(PUBLIC), allows(PRIVATE)) {
            (true, true) => "all",
            (true, false) => "public",
            (false, true) => "private",
            (false, false) => "none",
        };
        changed.insert(ALLOWED, Value::String(allowed.to_owned()));
        if !body.contains_key("members_can_create_repositories") {
            changed.insert(
                "members_can_create_repositories",
                Value::Bool(allowed != "none"),
            );
        }
    }
    updated.updated_at = ctx.now();
    let shown = view(ctx, &org);
    let urls = ctx.urls().clone();
    let tx = ctx.tx_mut()?;
    if !changed.is_empty() {
        let mut table = tx.table_mut::<OrgSettings>();
        table.get_mut().0.insert(org.id, Arc::new(changed));
    }
    tx.table_mut::<Accounts>().replace(updated.clone())?;
    Reply::json(&render(tx, &urls, &updated, shown))
}

fn cursor(text: &str) -> i64 {
    let text = text.trim_start();
    let text = text.strip_prefix('+').unwrap_or(text).as_bytes();
    let digit = |at: usize| text.get(at).is_some_and(u8::is_ascii_digit);
    let mut id = 0_i64;
    for (at, byte) in text.iter().enumerate() {
        match byte {
            b'0'..=b'9' => {
                id = id.saturating_mul(10).saturating_add(i64::from(byte - b'0'));
            }
            b'_' if at > 0 && digit(at - 1) && digit(at + 1) => {}
            _ => break,
        }
    }
    id
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let since = cursor(ctx.query().get("since").unwrap_or_default());
    let per_page = ctx.per_page();
    let mut orgs = ctx
        .tx()
        .table::<Accounts>()
        .since(since.saturating_add(1))
        .filter(|a| a.id > since && a.kind == AccountKind::Organization);
    let page: Vec<_> = orgs.by_ref().take(per_page).collect();
    let api = &ctx.urls().api;
    let mut link = String::new();
    if let Some(last) = page.last().filter(|_| orgs.next().is_some()) {
        let query = ctx.link_query("since", &last.id.to_string());
        link = format!("<{api}/organizations?{query}>; rel=\"next\", ");
    }
    let _ = write!(link, "<{api}/organizations{{?since}}>; rel=\"first\"");
    let rendered: Vec<_> = page
        .iter()
        .map(|org| OrganizationSimple::new(ctx.urls(), org))
        .collect();
    Reply::json(&rendered)?.header(LINK, &link)
}

fn list_for_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let login = ctx.param("username")?;
    let ghost = Account::ghost();
    let account = match tx.table::<Accounts>().by_login(login) {
        Some(account) => account.as_ref(),
        None if login.eq_ignore_ascii_case(&ghost.login) => &ghost,
        None => return Err(ApiError::not_found()),
    };
    let public = &tx.table::<PublicMemberships>().0;
    let accounts = tx.table::<Accounts>();
    let mut orgs: Vec<_> = tx
        .table::<Memberships>()
        .memberships_of(account.id)
        .filter(|m| m.state == MembershipState::Active)
        .filter(|m| public.contains(&m.id))
        .filter_map(|m| accounts.get(m.org_id))
        .collect();
    orgs.sort_by_key(|org| org.id);
    ctx.page(&orgs, |org| OrganizationSimple::new(ctx.urls(), org))
}
