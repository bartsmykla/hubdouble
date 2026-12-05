use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use http::{HeaderName, StatusCode};
use hubdouble_auth::{self as auth, Actor, Target};
use hubdouble_model::{
    Access, Account, ApiError, FieldError, Installation, OrgRole, Repo, RepoRole, Team,
    TeamPrivacy, TeamRole, Token, TokenKind,
};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Installations, Repos, Teams, Tx};
use serde_json::{Map, Value};

use crate::hierarchy::{TeamViewer, ancestors};
use crate::rest::{organization, signed_in, team};
use crate::schema::{self, Kind};
use crate::team_state::{self, TeamPermissions};
use crate::{
    MEMBER_WRITE, OWN_MEMBERSHIPS, TEAM_MEMBERSHIP, TEAM_ORG_SSO, TEAM_REPOSITORY_WRITE, TEAMS,
    admin_teams, events, members, view,
};

pub fn register(rest: &mut Registry) {
    rest.handle_by_role("teams/create", MEMBER_WRITE, create);
    rest.handle_by_role("teams/update-in-org", MEMBER_WRITE, update);
    rest.handle_by_role("teams/delete-in-org", MEMBER_WRITE, delete);
    rest.handle("teams/list-child-in-org", TEAMS, list_children);
    rest.handle("teams/list-repos-in-org", TEAM_MEMBERSHIP, list_repos);
    rest.handle_by_role(
        "teams/add-or-update-repo-permissions-in-org",
        TEAM_REPOSITORY_WRITE,
        add_repo,
    );
    rest.handle_by_role(
        "teams/remove-repo-in-org",
        TEAM_REPOSITORY_WRITE,
        remove_repo,
    );
    rest.handle(
        "teams/list-for-authenticated-user",
        OWN_MEMBERSHIPS,
        list_own,
    );
}

/// The organization and the team that `{org}` and `{team_slug}` name, `404` when the caller
/// cannot see the team.
pub fn named(ctx: &Ctx<'_>) -> Result<(Arc<Account>, Arc<Team>), ApiError> {
    signed_in(ctx)?;
    let org = organization(ctx.tx(), ctx.param("org")?)?.clone();
    let id = team(ctx, &org)?.id;
    let found = ctx
        .tx()
        .table::<Teams>()
        .get(id)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    Ok((org, found))
}

/// Whether the caller may change the team: an owner of its organization, an installation on
/// it, or a maintainer of the team.
pub fn manages(ctx: &Ctx<'_>, org: &Account, t: &Team) -> bool {
    match TeamViewer::new(ctx.tx(), ctx.actor(), org.id) {
        TeamViewer::Admin => true,
        TeamViewer::Member(user) => t
            .members
            .iter()
            .any(|m| m.user_id == user && m.role == TeamRole::Maintainer),
        TeamViewer::Outside => false,
    }
}

pub fn owns(ctx: &Ctx<'_>, org: &Account) -> bool {
    matches!(
        TeamViewer::new(ctx.tx(), ctx.actor(), org.id),
        TeamViewer::Admin
    )
}

pub fn not_manager() -> ApiError {
    ApiError::forbidden("You must be an organization owner or team maintainer to do this.")
}

pub fn invalid(resource: &str, field: &str, code: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: resource.to_owned(),
        field: field.to_owned(),
        code: code.to_owned(),
        message: None,
        value: None,
    })
}

fn team_invalid(field: &str) -> ApiError {
    invalid("Team", field, "invalid")
}

enum Patch<T> {
    Keep,
    Clear,
    Set(T),
}

impl<T> Patch<T> {
    fn value(self) -> Option<T> {
        match self {
            Patch::Set(value) => Some(value),
            Patch::Keep | Patch::Clear => None,
        }
    }
}

fn text(body: &Map<String, Value>, name: &str) -> Result<Patch<String>, ApiError> {
    match body.get(name) {
        None => Ok(Patch::Keep),
        Some(Value::Null) => Ok(Patch::Clear),
        Some(Value::String(s)) => Ok(Patch::Set(s.clone())),
        Some(_) => Err(team_invalid(name)),
    }
}

fn choice<T: Copy>(
    body: &Map<String, Value>,
    name: &str,
    choices: &[(&str, T)],
) -> Result<Option<T>, ApiError> {
    match body.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => choices
            .iter()
            .find(|(text, _)| text == s)
            .map(|(_, value)| Some(*value))
            .ok_or_else(|| team_invalid(name)),
        Some(_) => Err(team_invalid(name)),
    }
}

const PRIVACY: [(&str, TeamPrivacy); 2] = [
    ("secret", TeamPrivacy::Secret),
    ("closed", TeamPrivacy::Closed),
];

const NOTIFICATIONS: [(&str, bool); 2] = [
    ("notifications_enabled", true),
    ("notifications_disabled", false),
];

const CREATE_PERMISSIONS: [(&str, RepoRole); 2] =
    [("pull", RepoRole::Read), ("push", RepoRole::Write)];

const UPDATE_PERMISSIONS: [(&str, RepoRole); 3] = [
    ("pull", RepoRole::Read),
    ("push", RepoRole::Write),
    ("admin", RepoRole::Admin),
];

const REPO_PERMISSIONS: [(&str, RepoRole); 5] = [
    ("pull", RepoRole::Read),
    ("triage", RepoRole::Triage),
    ("push", RepoRole::Write),
    ("maintain", RepoRole::Maintain),
    ("admin", RepoRole::Admin),
];

fn name(body: &Map<String, Value>) -> Result<Option<(String, String)>, ApiError> {
    match text(body, "name")? {
        Patch::Keep => Ok(None),
        Patch::Set(name) => {
            let slug = admin_teams::slugify(&name);
            if slug.is_empty() {
                return Err(team_invalid("name"));
            }
            Ok(Some((name, slug)))
        }
        Patch::Clear => Err(team_invalid("name")),
    }
}

fn parent(
    ctx: &Ctx<'_>,
    org: &Account,
    body: &Map<String, Value>,
    current: Option<i64>,
) -> Result<Patch<Arc<Team>>, ApiError> {
    let tx = ctx.tx();
    let teams = tx.table::<Teams>();
    let viewer = TeamViewer::new(tx, ctx.actor(), org.id);
    let visible = |t: Option<&Arc<Team>>| {
        t.filter(|t| t.org_id == org.id && viewer.can_see(t))
            .cloned()
    };
    let (field, found) = match (body.get("parent_team_id"), body.get("parent_team_slug")) {
        (Some(Value::Number(id)), _) => (
            "parent_team_id",
            visible(id.as_i64().and_then(|id| teams.get(id))),
        ),
        (Some(Value::Null), _) | (None, Some(Value::Null)) => return Ok(Patch::Clear),
        (Some(_), _) => return Err(team_invalid("parent_team_id")),
        (None, Some(Value::String(slug))) => {
            ("parent_team_slug", visible(teams.by_slug(org.id, slug)))
        }
        (None, Some(_)) => return Err(team_invalid("parent_team_slug")),
        (None, None) => return Ok(Patch::Keep),
    };
    let found = found.ok_or_else(|| team_invalid(field))?;
    if found.privacy == TeamPrivacy::Secret {
        return Err(team_invalid(field));
    }
    if current != Some(found.id) && !manages(ctx, org, &found) {
        return Err(ApiError::forbidden(
            "You must be an organization owner or a maintainer of the parent team to nest a team under it.",
        ));
    }
    Ok(Patch::Set(found))
}

fn names(body: &Map<String, Value>, field: &str) -> Result<Vec<String>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| team_invalid(field))
            })
            .collect(),
        Some(_) => Err(team_invalid(field)),
    }
}

fn maintainers(tx: &Tx, org: &Account, logins: &[String]) -> Result<Vec<Arc<Account>>, ApiError> {
    logins
        .iter()
        .map(|login| {
            crate::rest::user(tx, login)
                .ok()
                .filter(|user| crate::hierarchy::org_role(tx, org.id, user.id).is_some())
                .cloned()
                .ok_or_else(|| team_invalid("maintainers"))
        })
        .collect()
}

const PRIVACY_NAMES: &[&str] = &["secret", "closed"];
const NOTIFICATION_NAMES: &[&str] = &["notifications_enabled", "notifications_disabled"];

const CREATE_SCHEMA: [schema::Field; 9] = [
    schema::field("name", Kind::Text),
    schema::field("description", Kind::Text),
    schema::field("maintainers", Kind::Texts),
    schema::field("repo_names", Kind::Texts),
    schema::field("privacy", Kind::Member(PRIVACY_NAMES)),
    schema::field("notification_setting", Kind::Member(NOTIFICATION_NAMES)),
    schema::field("permission", Kind::Member(&["pull", "push"])),
    schema::field("parent_team_id", Kind::Number),
    schema::field("parent_team_slug", Kind::Text),
];

const UPDATE_SCHEMA: [schema::Field; 7] = [
    schema::field("name", Kind::Text),
    schema::field("description", Kind::Text),
    schema::field("privacy", Kind::Member(PRIVACY_NAMES)),
    schema::field("notification_setting", Kind::Member(NOTIFICATION_NAMES)),
    schema::field("permission", Kind::Member(&["pull", "push", "admin"])),
    schema::nullable("parent_team_id", Kind::Number),
    schema::nullable("parent_team_slug", Kind::Text),
];

fn sees(ctx: &Ctx<'_>, repo: &Repo) -> bool {
    auth::can_see(ctx.tx(), ctx.actor(), repo)
        && within_token_scope(ctx, repo)
        && (!repo.is_private()
            || ctx
                .tx()
                .table::<Accounts>()
                .get(repo.owner_id)
                .is_none_or(|owner| members::sso_passed(ctx, owner)))
}

fn within_token_scope(ctx: &Ctx<'_>, repo: &Repo) -> bool {
    match ctx.actor() {
        Actor::Installation { .. } => auth::installation_covers(ctx.actor(), repo),
        Actor::User { token, .. } => {
            let Some(app) = token.app_id.filter(|_| token.kind == TokenKind::User) else {
                return true;
            };
            ctx.tx()
                .table::<Installations>()
                .of(app, repo.owner_id)
                .filter(|i| i.suspended_at.is_none() && reaches(token, i))
                .is_some_and(|i| auth::installation_selects(i, repo))
                && (token.installation_id.is_none()
                    || token
                        .repo_ids
                        .as_ref()
                        .is_none_or(|ids| ids.contains(&repo.id)))
        }
        Actor::Anonymous | Actor::App { .. } => true,
    }
}

fn repositories(
    ctx: &Ctx<'_>,
    org: &Account,
    names: &[String],
) -> Result<Vec<Arc<Repo>>, ApiError> {
    let tx = ctx.tx();
    names
        .iter()
        .map(|full_name| {
            let repo = full_name
                .split_once('/')
                .and_then(|(owner, name)| {
                    let owner = tx.table::<Accounts>().by_login(owner)?;
                    tx.table::<Repos>().by_name(owner.id, name)
                })
                .filter(|repo| sees(ctx, repo))
                .filter(|repo| admin_teams::org_owns(tx, org.id, repo))
                .cloned()
                .ok_or_else(|| team_invalid("repo_names"))?;
            administers(ctx, org, &repo)?;
            if repo.archived {
                return Err(ApiError::new(403, auth::ARCHIVED_REST)
                    .with_docs("https://docs.github.com/rest/teams/teams#create-a-team"));
            }
            Ok(repo)
        })
        .collect()
}

fn source(ctx: &Ctx<'_>, org: &Arc<Account>) -> i64 {
    members::sender(ctx, org)
}

fn create(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    signed_in(ctx)?;
    let org = organization(ctx.tx(), ctx.param("org")?)?.clone();
    if matches!(
        TeamViewer::new(ctx.tx(), ctx.actor(), org.id),
        TeamViewer::Outside
    ) {
        return Err(ApiError::forbidden(format!(
            "You must be a member of {} to create a team.",
            org.login
        )));
    }
    let mut body: Map<String, Value> = ctx.body()?;
    if ctx.header("x-github-api-version") == Some("2026-03-10") {
        body.remove("permission");
    }
    schema::check(&body, &CREATE_SCHEMA, &["name"])?;
    if body.contains_key("parent_team_id") {
        body.remove("parent_team_slug");
    }
    let (name, slug) = name(&body)?.ok_or_else(|| invalid("Team", "name", "missing_field"))?;
    let description = Some(text(&body, "description")?.value().unwrap_or_default());
    let notifications = choice(&body, "notification_setting", &NOTIFICATIONS)?.unwrap_or(true);
    let permission = choice(&body, "permission", &CREATE_PERMISSIONS)?.unwrap_or(RepoRole::Read);
    let parent = parent(ctx, &org, &body, None)?.value();
    let privacy = choice(&body, "privacy", &PRIVACY)?.unwrap_or(if parent.is_some() {
        TeamPrivacy::Closed
    } else {
        TeamPrivacy::Secret
    });
    if privacy == TeamPrivacy::Secret && parent.is_some() {
        return Err(team_invalid("privacy"));
    }
    let maintainers = maintainers(ctx.tx(), &org, &names(&body, "maintainers")?)?;
    let repos = repositories(ctx, &org, &names(&body, "repo_names")?)?;
    admin_teams::unique(ctx.tx(), org.id, 0, &name, &slug)?;
    let creator = match ctx.actor() {
        Actor::User { user, .. } => Some(user.clone()),
        _ => None,
    };
    let sender = source(ctx, &org);
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let source = events::Source { org: &org, sender };
    let id = tx.next_id();
    admin_teams::insert(
        tx,
        &source,
        admin_teams::NewTeam {
            id,
            name,
            slug,
            description,
            privacy,
            parent_id: parent.map(|p| p.id),
            notifications_enabled: notifications,
            permission,
        },
        now,
    )?;
    for user in creator.iter().chain(&maintainers) {
        let current = admin_teams::current(tx, id)?;
        admin_teams::change_member(tx, &source, &current, user, now, Some(TeamRole::Maintainer))?;
    }
    for repo in &repos {
        let current = admin_teams::current(tx, id)?;
        admin_teams::change_repo(tx, &source, &current, repo, now, Some(permission))?;
    }
    let created = admin_teams::current(ctx.tx(), id)?;
    Ok(Reply::json(&view::full_team(ctx, &org, &created))?.status(StatusCode::CREATED))
}

fn update(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (org, t) = named(ctx)?;
    update_team(ctx, &org, &t)
}

/// `PATCH` of a team, by slug today and by ID through the legacy route.
pub fn update_team(
    ctx: &mut Ctx<'_>,
    org: &Arc<Account>,
    old: &Arc<Team>,
) -> Result<Reply, ApiError> {
    if !manages(ctx, org, old) {
        return Err(not_manager());
    }
    let body: Map<String, Value> = ctx.body()?;
    schema::check(&body, &UPDATE_SCHEMA, &[])?;
    let mut changed = Team::clone(old);
    let same_name = body.get("name").and_then(Value::as_str) == Some(old.name.as_str());
    if !same_name && let Some((name, slug)) = name(&body)? {
        admin_teams::unique(ctx.tx(), org.id, old.id, &name, &slug)?;
        changed.name = name;
        changed.slug = slug;
    }
    match text(&body, "description")? {
        Patch::Keep => {}
        Patch::Clear => changed.description = None,
        Patch::Set(description) => changed.description = Some(description),
    }
    if let Some(privacy) = choice(&body, "privacy", &PRIVACY)? {
        changed.privacy = privacy;
    }
    if let Some(notifications) = choice(&body, "notification_setting", &NOTIFICATIONS)? {
        changed.notifications_enabled = notifications;
    }
    let permission = choice(&body, "permission", &UPDATE_PERMISSIONS)?;
    match parent(ctx, org, &body, old.parent_id)? {
        Patch::Keep => {}
        Patch::Clear => {
            let current = old
                .parent_id
                .and_then(|id| ctx.tx().table::<Teams>().get(id));
            if current.is_some_and(|parent| !manages(ctx, org, parent)) {
                return Err(ApiError::forbidden(
                    "You must be an organization owner or a maintainer of the parent team to take a team out of it.",
                ));
            }
            changed.parent_id = None;
        }
        Patch::Set(parent) => {
            let teams = ctx.tx().table::<Teams>();
            if parent.id == old.id || ancestors(teams, &parent).any(|up| up.id == old.id) {
                let field = if body.contains_key("parent_team_id") {
                    "parent_team_id"
                } else {
                    "parent_team_slug"
                };
                return Err(team_invalid(field));
            }
            changed.parent_id = Some(parent.id);
        }
    }
    if admin_teams::nested_secret(ctx.tx(), &changed) {
        return Err(team_invalid("privacy"));
    }
    let sender = source(ctx, org);
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let source = events::Source { org, sender };
    let moved = permission.is_some_and(|p| team_state::set_permission(tx, old.id, p));
    let edited = moved || changed != **old;
    let saved = admin_teams::save(tx, &source, old, changed, now, moved)?;
    let status = if edited {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok(Reply::json(&view::full_team(ctx, org, &saved))?.status(status))
}

fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (org, t) = named(ctx)?;
    delete_team(ctx, &org, t)
}

/// `DELETE` of a team with its child teams; only an owner may delete a team that has some.
pub fn delete_team(ctx: &mut Ctx<'_>, org: &Arc<Account>, t: Arc<Team>) -> Result<Reply, ApiError> {
    if !manages(ctx, org, &t) {
        return Err(not_manager());
    }
    let parent = ctx
        .tx()
        .table::<Teams>()
        .child_teams(t.id)
        .any(|child| child.org_id == org.id && child.id != t.id);
    if parent && !owns(ctx, org) {
        return Err(ApiError::forbidden(
            "Only organization owners can delete a team that has child teams.",
        ));
    }
    let sender = source(ctx, org);
    let source = events::Source { org, sender };
    admin_teams::remove(ctx.tx_mut()?, &source, t)?;
    Ok(Reply::empty())
}

fn list_children(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (org, t) = named(ctx)?;
    children(ctx, &org, &t)
}

/// The child teams of the team that the caller can see, by team ID. The caller must first have
/// found the team as one the signed-in caller can see, as GitHub answers only for a visible
/// team.
pub fn children(ctx: &Ctx<'_>, org: &Account, t: &Team) -> Result<Reply, ApiError> {
    let viewer = TeamViewer::new(ctx.tx(), ctx.actor(), org.id);
    let mut items: Vec<&Arc<Team>> = ctx
        .tx()
        .table::<Teams>()
        .child_teams(t.id)
        .filter(|child| child.org_id == org.id && child.id != t.id && viewer.can_see(child))
        .collect();
    items.sort_by_key(|child| child.id);
    ctx.page(&items, |child| view::team(ctx, org, child, viewer))
}

fn list_repos(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (_, t) = named(ctx)?;
    repos(ctx, &t)
}

/// The repositories of the team and of its ancestors that the caller can see and that the
/// team's organization owns or directly forked, by repository ID, each with the highest role a
/// team on the way gives; a grant on a repository moved elsewhere gives no access, as the access
/// rule reads it, so it is left out. The caller must first have found the
/// team as one the signed-in caller can see, as GitHub answers only for a visible team.
pub fn repos(ctx: &Ctx<'_>, t: &Team) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let mut roles: BTreeMap<i64, RepoRole> = BTreeMap::new();
    for granted in std::iter::once(t)
        .chain(ancestors(tx.table::<Teams>(), t).map(AsRef::as_ref))
        .flat_map(|t| &t.repos)
    {
        let role = roles.entry(granted.repo_id).or_insert(granted.role);
        *role = (*role).max(granted.role);
    }
    let accounts = tx.table::<Accounts>();
    let items: Vec<(&Arc<Repo>, &Arc<Account>, RepoRole)> = roles
        .into_iter()
        .filter_map(|(id, role)| {
            let repo = tx.table::<Repos>().get(id)?;
            Some((repo, accounts.get(repo.owner_id)?, role))
        })
        .filter(|(repo, _, _)| admin_teams::org_owns(tx, t.org_id, repo) && sees(ctx, repo))
        .collect();
    ctx.page(&items, |(repo, owner, role)| {
        view::team_repository(ctx.tx(), ctx.urls(), repo, owner, *role)
    })
}

fn administers(ctx: &Ctx<'_>, org: &Account, repo: &Repo) -> Result<(), ApiError> {
    let tx = ctx.tx();
    let integration = || {
        ApiError::forbidden("Resource not accessible by integration").with_header(
            "X-Accepted-GitHub-Permissions",
            "administration=write,members=read",
        )
    };
    match ctx.actor() {
        Actor::User { user, token } => {
            if let Some(app) = token.app_id.filter(|_| token.kind == TokenKind::User) {
                let scoped = token.installation_id.is_some();
                let granted = tx
                    .table::<Installations>()
                    .of(app, repo.owner_id)
                    .filter(|i| i.suspended_at.is_none() && reaches(token, i))
                    .is_some_and(|i| {
                        let level = i.permissions.get("administration").copied();
                        let level = if scoped {
                            level.min(token.permissions.get("administration").copied())
                        } else {
                            level
                        };
                        auth::installation_selects(i, repo)
                            && (!scoped
                                || token
                                    .repo_ids
                                    .as_ref()
                                    .is_none_or(|ids| ids.contains(&repo.id)))
                            && level.is_some_and(|level| level >= Access::Write)
                    });
                if !granted {
                    return Err(integration());
                }
            }
            let scoped = token.kind != TokenKind::Personal
                || token
                    .scopes
                    .iter()
                    .any(|scope| scope == "repo" || scope == "public_repo" && !repo.is_private());
            if !scoped {
                let wanted = if repo.is_private() {
                    "repo"
                } else {
                    "public_repo, repo"
                };
                return Err(ApiError::forbidden(
                    "Resource not accessible by personal access token",
                )
                .with_header("X-Accepted-OAuth-Scopes", wanted));
            }
            if auth::repo_role(tx, user.id, repo) == Some(RepoRole::Admin) {
                Ok(())
            } else {
                Err(no_admin())
            }
        }
        Actor::Installation { .. } => {
            if !auth::installation_covers(ctx.actor(), repo) {
                Err(no_admin())
            } else if members::app_holds(ctx, org, "administration", Access::Write) {
                Ok(())
            } else {
                Err(integration())
            }
        }
        Actor::Anonymous | Actor::App { .. } => Err(no_admin()),
    }
}

fn reaches(token: &Token, installation: &Installation) -> bool {
    token.installation_id.is_none_or(|id| id == installation.id)
}

fn no_admin() -> ApiError {
    ApiError::forbidden("Must have admin rights to Repository.")
}

fn team_repository(ctx: &Ctx<'_>, org: &Arc<Account>) -> Result<Arc<Repo>, ApiError> {
    auth::authorize_operation(
        ctx.tx(),
        ctx.actor(),
        &TEAM_ORG_SSO,
        Target::Org(org),
        false,
    )?;
    let repo = ctx.repo()?.clone();
    if !admin_teams::org_owns(ctx.tx(), org.id, &repo) {
        return Err(invalid("TeamRepository", "repository", "invalid"));
    }
    Ok(repo)
}

fn add_repo(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (org, t) = named_after_org_check(ctx)?;
    add_team_repo(ctx, &org, &t)
}

fn named_after_org_check(ctx: &Ctx<'_>) -> Result<(Arc<Account>, Arc<Team>), ApiError> {
    signed_in(ctx)?;
    let org = organization(ctx.tx(), ctx.param("org")?)?;
    auth::authorize_operation(
        ctx.tx(),
        ctx.actor(),
        &TEAM_ORG_SSO,
        Target::Org(org),
        false,
    )?;
    named(ctx)
}

/// `PUT` of a repository on a team; without `permission`, the team's own default applies. The
/// caller must first have checked the organization's SSO and found the team as one the
/// signed-in caller can see, as GitHub asks that the caller "must be able to see the team".
pub fn add_team_repo(ctx: &mut Ctx<'_>, org: &Arc<Account>, t: &Team) -> Result<Reply, ApiError> {
    let body: Map<String, Value> = ctx.body()?;
    schema::check(&body, &[schema::field("permission", Kind::Text)], &[])?;
    let repo = team_repository(ctx, org)?;
    administers(ctx, org, &repo)?;
    let role = match choice(&body, "permission", &REPO_PERMISSIONS)
        .map_err(|_| invalid("TeamRepository", "permission", "invalid"))?
    {
        Some(role) => role,
        None => ctx.tx().table::<TeamPermissions>().of(t.id),
    };
    let sender = source(ctx, org);
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let source = events::Source { org, sender };
    admin_teams::change_repo(tx, &source, t, &repo, now, Some(role))?;
    Ok(Reply::empty())
}

fn remove_repo(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (org, t) = named_after_org_check(ctx)?;
    remove_team_repo(ctx, &org, &t)
}

/// `DELETE` of a repository from a team, by a team manager or an admin of the repository. The
/// caller must first have checked the organization's SSO and found the team as one the
/// signed-in caller can see, as an admin of the repository removes it only from a visible team.
pub fn remove_team_repo(
    ctx: &mut Ctx<'_>,
    org: &Arc<Account>,
    t: &Team,
) -> Result<Reply, ApiError> {
    auth::authorize_operation(
        ctx.tx(),
        ctx.actor(),
        &TEAM_ORG_SSO,
        Target::Org(org),
        false,
    )?;
    let repo = ctx.repo()?.clone();
    if !manages(ctx, org, t) {
        administers(ctx, org, &repo)?;
    }
    if !t.repos.iter().any(|r| r.repo_id == repo.id) {
        return Ok(Reply::empty());
    }
    let sender = source(ctx, org);
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let source = events::Source { org, sender };
    admin_teams::change_repo(tx, &source, t, &repo, now, None)?;
    Ok(Reply::empty())
}

fn list_own(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Actor::User { user, token } = ctx.actor() else {
        return Err(ApiError::new(401, "Requires authentication"));
    };
    let app = token.app_id.filter(|_| token.kind == TokenKind::User);
    let tx = ctx.tx();
    let teams = tx.table::<Teams>();
    let mut ids = BTreeSet::new();
    for joined in teams.teams_of(user.id) {
        ids.insert(joined.id);
        ids.extend(ancestors(teams, joined).map(|up| up.id));
    }
    let accounts = tx.table::<Accounts>();
    let (shown, behind_sso): (Vec<_>, Vec<_>) = ids
        .into_iter()
        .filter_map(|id| {
            let t = teams.get(id)?;
            Some((t, accounts.get(t.org_id)?))
        })
        .filter(|(_, org)| {
            app.is_none_or(|app| {
                tx.table::<Installations>()
                    .of(app, org.id)
                    .is_some_and(|i| i.suspended_at.is_none() && reaches(token, i))
            })
        })
        .partition(|(_, org)| members::sso_passed(ctx, org));
    let me = user.id;
    let mut public: BTreeMap<i64, usize> = BTreeMap::new();
    for (_, org) in &shown {
        public
            .entry(org.id)
            .or_insert_with(|| view::public_repos(tx, org.id));
    }
    let reply = ctx.page(&shown, |(t, org)| {
        let viewer = match crate::hierarchy::org_role(tx, org.id, me) {
            Some(OrgRole::Admin) => TeamViewer::Admin,
            Some(OrgRole::Member) => TeamViewer::Member(me),
            None => TeamViewer::Outside,
        };
        let public = public.get(&org.id).copied().unwrap_or_default();
        view::full_team_as(ctx, org, t, viewer, public)
    })?;
    let orgs: BTreeSet<i64> = behind_sso.iter().map(|(_, org)| org.id).collect();
    if orgs.is_empty() {
        return Ok(reply);
    }
    let ids: Vec<String> = orgs.iter().map(ToString::to_string).collect();
    reply.header(
        HeaderName::from_static("x-github-sso"),
        &format!("partial-results; organizations={}", ids.join(",")),
    )
}
