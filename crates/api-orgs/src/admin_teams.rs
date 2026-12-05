use std::collections::HashSet;
use std::sync::Arc;

use http::Method;
use hubdouble_admin::{Admin, SeedCtx};
use hubdouble_model::{
    Account, AccountKind, ApiError, FieldError, MembershipState, OrgRole, Repo, RepoRole, Team,
    TeamMember, TeamPrivacy, TeamRepo, TeamRole, Timestamp, node_id,
};
use hubdouble_rest::Params;
use hubdouble_store::{Deleted, Memberships, Repos, Teams, Tx, TxMut};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::admin::{self, Permission, Sender, decode, invalid, org, param, read, sender, write};
use crate::team_state::{self, DefaultPermission};
use crate::{changes, events, hierarchy, rest};

pub fn register(admin: &mut Admin) {
    admin.kind("team", seed);
    let team = "/team/{org}/{slug}";
    admin.route(Method::GET, team, read(get));
    admin.route(Method::PATCH, team, write(edit));
    admin.route(Method::DELETE, team, write(delete));
    let member = "/team/{org}/{slug}/members/{login}";
    admin.route(Method::PUT, member, write(put_member));
    admin.route(Method::DELETE, member, write(remove_member));
    let repo = "/team/{org}/{slug}/repos/{owner}/{repo}";
    admin.route(Method::PUT, repo, write(put_repo));
    admin.route(Method::DELETE, repo, write(remove_repo));
}

#[derive(Deserialize)]
struct Seed {
    id: Option<i64>,
    #[serde(alias = "organization")]
    org: String,
    name: String,
    slug: Option<String>,
    parent: Option<String>,
    privacy: Option<TeamPrivacy>,
    description: Option<String>,
    notifications_enabled: Option<bool>,
    permission: Option<DefaultPermission>,
    sender: Option<String>,
    #[serde(default)]
    members: Vec<MemberSeed>,
    #[serde(default)]
    repositories: Vec<RepoSeed>,
}

#[derive(Deserialize)]
struct MemberSeed {
    login: String,
    role: Option<TeamRole>,
}

#[derive(Deserialize)]
struct RepoSeed {
    #[serde(alias = "name")]
    repository: String,
    permission: Option<RepoRole>,
}

fn seed(ctx: &mut SeedCtx<'_>, body: Value) -> Result<(), ApiError> {
    let seed: Seed = decode(body)?;
    let tx = &mut ctx.tx;
    let org = rest::organization(tx, &seed.org)?.clone();
    let source = events::Source {
        org: &org,
        sender: sender(tx, &org, seed.sender.as_deref())?,
    };
    let id = seed.id.unwrap_or_else(|| tx.next_id());
    let now = ctx.clock.now();
    let slug = seed
        .slug
        .map_or_else(|| slugify(&seed.name), |slug| slug.to_ascii_lowercase());
    check_slug(&slug)?;
    let privacy = seed.privacy.unwrap_or(TeamPrivacy::Closed);
    let parent_id = parent(
        tx.table::<Teams>(),
        org.id,
        id,
        privacy,
        seed.parent.as_deref(),
    )?;
    insert(
        tx,
        &source,
        NewTeam {
            id,
            name: seed.name,
            slug,
            description: seed.description,
            privacy,
            parent_id,
            notifications_enabled: seed.notifications_enabled.unwrap_or(true),
            permission: seed
                .permission
                .map_or(RepoRole::Read, DefaultPermission::role),
        },
        now,
    )?;
    for member in seed.members {
        let user = rest::user(tx, &member.login)?.clone();
        let team = current(tx, id)?;
        change_member(
            tx,
            &source,
            &team,
            &user,
            now,
            Some(member.role.unwrap_or(TeamRole::Member)),
        )?;
    }
    for repo in seed.repositories {
        let (owner, name) = repo
            .repository
            .split_once('/')
            .unwrap_or((&org.login, &repo.repository));
        let repository = admin::repo(tx, owner, name)?;
        let team = current(tx, id)?;
        change_repo(
            tx,
            &source,
            &team,
            &repository,
            now,
            Some(repo.permission.unwrap_or(RepoRole::Read)),
        )?;
    }
    Ok(())
}

const FOLDS: [(&str, &str); 13] = [
    ("đð", "d"),
    ("ħ", "h"),
    ("ı", "i"),
    ("ŀł", "l"),
    ("ŉ", "n"),
    ("ø", "o"),
    ("ŧ", "t"),
    ("ß", "ss"),
    ("æ", "ae"),
    ("œ", "oe"),
    ("þ", "th"),
    ("ĳ", "ij"),
    ("ƒ", "f"),
];

/// Refuses a team name or slug that another team of the organization has, without case, with
/// GitHub's answer to a duplicate name.
pub fn unique(tx: &Tx, org_id: i64, team_id: i64, name: &str, slug: &str) -> Result<(), ApiError> {
    let taken = tx.table::<Teams>().children(org_id).any(|t| {
        t.id != team_id
            && (t.slug.eq_ignore_ascii_case(slug) || t.name.to_lowercase() == name.to_lowercase())
    });
    if taken {
        return Err(
            ApiError::unprocessable("Validation Failed").with_error(FieldError {
                resource: "Team".to_owned(),
                field: "data".to_owned(),
                code: "unprocessable".to_owned(),
                message: Some("Name must be unique for this org".to_owned()),
                value: None,
            }),
        );
    }
    Ok(())
}

/// A team to create, without members and repositories, which join it after.
pub struct NewTeam {
    pub id: i64,
    pub name: String,
    pub slug: String,
    pub description: Option<String>,
    pub privacy: TeamPrivacy,
    pub parent_id: Option<i64>,
    pub notifications_enabled: bool,
    pub permission: RepoRole,
}

/// Stores a new team of the source's organization with its `permission`, and sends `team`
/// `created`; the seed, the admin API and `POST /orgs/{org}/teams` all create through it.
pub fn insert(
    tx: &mut TxMut<'_>,
    source: &events::Source<'_>,
    new: NewTeam,
    now: Timestamp,
) -> Result<Arc<Team>, ApiError> {
    unique(tx, source.org.id, new.id, &new.name, &new.slug)?;
    let team = tx.table_mut::<Teams>().insert(Team {
        id: new.id,
        node_id: node_id::entity(node_id::TEAM, new.id),
        org_id: source.org.id,
        name: new.name,
        slug: new.slug,
        description: new.description,
        privacy: new.privacy,
        parent_id: new.parent_id,
        notifications_enabled: new.notifications_enabled,
        members: Vec::new(),
        repos: Vec::new(),
        created_at: now,
        updated_at: now,
    })?;
    team_state::set_permission(tx, new.id, new.permission);
    events::team(tx, source, "created", &team, None, None);
    Ok(team)
}

/// GitHub's slug of a team name: lowercase ASCII letters, digits and underscores, Latin letters
/// with marks folded to their base letters, as the description's `My TEam Näme` gives
/// `my-team-name`, and a hyphen for each run of anything else, so the slug fits the team's
/// `html_url`.
pub fn slugify(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut gap = false;
    for c in name.nfd().flat_map(char::to_lowercase) {
        if is_combining_mark(c) {
            continue;
        }
        let folded = FOLDS
            .iter()
            .find(|(from, _)| from.contains(c))
            .map(|(_, to)| *to);
        let mut push = |c: char| {
            if c.is_ascii_alphanumeric() || c == '_' {
                if gap && !slug.is_empty() {
                    slug.push('-');
                }
                gap = false;
                slug.push(c);
            } else {
                gap = true;
            }
        };
        match folded {
            Some(to) => to.chars().for_each(&mut push),
            None => push(c),
        }
    }
    slug
}

fn check_slug(slug: &str) -> Result<(), ApiError> {
    if slug.is_empty()
        || !slug
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(invalid(
            "slug",
            "A team slug contains only ASCII letters, digits, hyphens and underscores",
        ));
    }
    Ok(())
}

fn parent(
    teams: &Teams,
    org_id: i64,
    team_id: i64,
    privacy: TeamPrivacy,
    slug: Option<&str>,
) -> Result<Option<i64>, ApiError> {
    let Some(slug) = slug else { return Ok(None) };
    let team = teams
        .by_slug(org_id, slug)
        .ok_or_else(|| invalid("parent", "No such parent team"))?;
    if team.id == team_id
        || hierarchy::ancestors(teams, team).any(|ancestor| ancestor.id == team_id)
    {
        return Err(invalid("parent", "A team cannot be its own ancestor"));
    }
    if privacy == TeamPrivacy::Secret || team.privacy == TeamPrivacy::Secret {
        return Err(invalid("parent", "A secret team cannot be nested"));
    }
    Ok(Some(team.id))
}

pub fn current(tx: &Tx, id: i64) -> Result<Arc<Team>, ApiError> {
    tx.table::<Teams>()
        .get(id)
        .cloned()
        .ok_or_else(ApiError::not_found)
}

fn lookup(tx: &Tx, params: &Params) -> Result<(Arc<Account>, Arc<Team>), ApiError> {
    let org = org(tx, params)?;
    let team = tx
        .table::<Teams>()
        .by_slug(org.id, param(params, "slug")?)
        .ok_or_else(ApiError::not_found)?;
    Ok((org.clone(), team.clone()))
}

fn get(tx: &Tx, params: &Params) -> Result<Value, ApiError> {
    let (_, team) = lookup(tx, params)?;
    let mut stored = serde_json::to_value(&team).map_err(|e| ApiError::internal(e.to_string()))?;
    let permission = tx.table::<team_state::TeamPermissions>().of(team.id);
    stored["permission"] = json!(team_state::legacy_permission(permission));
    Ok(stored)
}

#[derive(Deserialize)]
struct Edit {
    name: Option<String>,
    slug: Option<String>,
    #[serde(default)]
    description: PatchText,
    #[serde(default)]
    parent: PatchText,
    privacy: Option<TeamPrivacy>,
    notifications_enabled: Option<bool>,
    permission: Option<DefaultPermission>,
    sender: Option<String>,
}

#[derive(Default)]
enum PatchText {
    #[default]
    Unset,
    Set(Option<String>),
}

impl<'de> Deserialize<'de> for PatchText {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Option::<String>::deserialize(d).map(Self::Set)
    }
}

fn edit(tx: &mut TxMut<'_>, params: &Params, now: Timestamp, body: Value) -> Result<(), ApiError> {
    let input: Edit = decode(body)?;
    let (org, old) = lookup(tx, params)?;
    let source = events::Source {
        org: &org,
        sender: sender(tx, &org, input.sender.as_deref())?,
    };
    let mut team = (*old).clone();
    if let Some(name) = input.name.filter(|name| *name != team.name) {
        team.slug = slugify(&name);
        team.name = name;
    }
    if let Some(slug) = input.slug {
        team.slug = slug.to_ascii_lowercase();
    }
    check_slug(&team.slug)?;
    if let PatchText::Set(description) = input.description {
        team.description = description;
    }
    if let Some(privacy) = input.privacy {
        team.privacy = privacy;
    }
    if let PatchText::Set(parent_slug) = input.parent {
        team.parent_id = parent(
            tx.table::<Teams>(),
            org.id,
            team.id,
            team.privacy,
            parent_slug.as_deref(),
        )?;
    }
    if let Some(notify) = input.notifications_enabled {
        team.notifications_enabled = notify;
    }
    if nested_secret(tx, &team) {
        return Err(invalid("privacy", "A secret team cannot be nested"));
    }
    let moved = input
        .permission
        .is_some_and(|p| team_state::set_permission(tx, team.id, p.role()));
    save(tx, &source, &old, team, now, moved)?;
    Ok(())
}

/// Whether the team is secret and has a parent or a child team, which GitHub refuses: "When a
/// team is nested, the `privacy` for parent teams cannot be `secret`".
pub fn nested_secret(tx: &Tx, team: &Team) -> bool {
    team.privacy == TeamPrivacy::Secret
        && (team.parent_id.is_some()
            || tx
                .table::<Teams>()
                .child_teams(team.id)
                .any(|child| child.org_id == team.org_id && child.id != team.id))
}

/// Stores an edited team and sends `team` `edited` with what changed, when anything did;
/// `permission_moved` tells that the team's `permission`, kept apart, changed with it.
pub fn save(
    tx: &mut TxMut<'_>,
    source: &events::Source<'_>,
    old: &Team,
    mut team: Team,
    now: Timestamp,
    permission_moved: bool,
) -> Result<Arc<Team>, ApiError> {
    if team == *old && !permission_moved {
        return current(tx, team.id);
    }
    if team.name != old.name || team.slug != old.slug {
        unique(tx, team.org_id, team.id, &team.name, &team.slug)?;
    }
    let mut changes = Map::new();
    if team.name != old.name {
        changes.insert("name".into(), json!({ "from": old.name }));
    }
    if team.description != old.description {
        let before = old.description.as_deref().unwrap_or_default();
        changes.insert("description".into(), json!({ "from": before }));
    }
    if team.privacy != old.privacy {
        changes.insert("privacy".into(), json!({ "from": old.privacy.as_str() }));
    }
    if team.notifications_enabled != old.notifications_enabled {
        let from = if old.notifications_enabled {
            "notifications_enabled"
        } else {
            "notifications_disabled"
        };
        changes.insert("notification_setting".into(), json!({ "from": from }));
    }
    team.updated_at = now;
    let moved = (team.parent_id != old.parent_id).then(|| {
        let org_id = old.org_id;
        let old = std::slice::from_ref(old);
        changes::reached_forks(tx, org_id, &granted_repos(tx, old), &members_below(tx, old))
    });
    let saved = Arc::new(team);
    tx.table_mut::<Teams>().replace(saved.clone())?;
    events::team(tx, source, "edited", &saved, None, Some(changes));
    if let Some(reach) = moved {
        changes::revoke_forks(tx, Some(saved.org_id), &reach)?;
        return current(tx, saved.id);
    }
    Ok(saved)
}

fn delete(tx: &mut TxMut<'_>, params: &Params, _: Timestamp, body: Value) -> Result<(), ApiError> {
    let input: Sender = decode(body)?;
    let (org, team) = lookup(tx, params)?;
    let source = events::Source {
        org: &org,
        sender: sender(tx, &org, input.sender.as_deref())?,
    };
    remove(tx, &source, team)
}

/// Deletes a team with its child teams, and sends `team` `deleted` for each.
pub fn remove(
    tx: &mut TxMut<'_>,
    source: &events::Source<'_>,
    team: Arc<Team>,
) -> Result<(), ApiError> {
    let org_id = team.org_id;
    let mut seen = HashSet::from([team.id]);
    let mut gone = vec![team];
    let mut next = 0;
    while let Some(parent) = gone.get(next).map(|t| t.id) {
        gone.extend(
            tx.table::<Teams>()
                .child_teams(parent)
                .filter(|t| t.org_id == org_id && seen.insert(t.id))
                .cloned(),
        );
        next += 1;
    }
    for team in &gone {
        events::team(tx, source, "deleted", team, None, None);
    }
    let mut lost: Vec<i64> = gone
        .iter()
        .flat_map(|t| {
            let members: Vec<i64> = t.members.iter().map(|m| m.user_id).collect();
            changes::reached_forks(
                tx,
                org_id,
                &granted_repos(tx, std::slice::from_ref(t)),
                &members,
            )
        })
        .collect();
    lost.sort_unstable();
    lost.dedup();
    tx.delete(&Deleted::Team(gone[0].clone()))?;
    changes::revoke_forks(tx, Some(org_id), &lost)
}

fn members_below(tx: &Tx, teams: &[Team]) -> Vec<i64> {
    let table = tx.table::<Teams>();
    let ids: std::collections::BTreeSet<i64> = teams
        .iter()
        .flat_map(|t| std::iter::once(t).chain(hierarchy::descendants(table, t).map(AsRef::as_ref)))
        .flat_map(|t| t.members.iter().map(|m| m.user_id))
        .collect();
    ids.into_iter().collect()
}

#[derive(Deserialize)]
struct MemberInput {
    role: Option<TeamRole>,
    sender: Option<String>,
}

fn put_member(
    tx: &mut TxMut<'_>,
    params: &Params,
    now: Timestamp,
    body: Value,
) -> Result<(), ApiError> {
    let input: MemberInput = decode(body)?;
    member_action(
        tx,
        params,
        now,
        input.sender.as_deref(),
        Some(input.role.unwrap_or(TeamRole::Member)),
    )
}

fn remove_member(
    tx: &mut TxMut<'_>,
    params: &Params,
    now: Timestamp,
    body: Value,
) -> Result<(), ApiError> {
    let input: Sender = decode(body)?;
    member_action(tx, params, now, input.sender.as_deref(), None)
}

fn member_action(
    tx: &mut TxMut<'_>,
    params: &Params,
    now: Timestamp,
    author: Option<&str>,
    role: Option<TeamRole>,
) -> Result<(), ApiError> {
    let (org, team) = lookup(tx, params)?;
    let user = rest::user(tx, param(params, "login")?)?.clone();
    let source = events::Source {
        org: &org,
        sender: sender(tx, &org, author)?,
    };
    match role {
        Some(role) => join_or_invite(tx, &source, &team, &user, role, now),
        None => change_member(tx, &source, &team, &user, now, None),
    }
}

/// Refuses, with the `422` on `TeamMember` `user`, an organization and a bot that is not a
/// member of the team's organization, as the organization invitation that would follow invites
/// users only.
pub fn joinable(tx: &Tx, org_id: i64, account: &Account) -> Result<(), ApiError> {
    let outside_bot =
        account.kind == AccountKind::Bot && hierarchy::org_role(tx, org_id, account.id).is_none();
    if account.kind == AccountKind::Organization || outside_bot {
        return Err(crate::teams::invalid("TeamMember", "user", "invalid"));
    }
    Ok(())
}

/// Adds a user to a team: an active member of the organization joins at once, and anyone else
/// gets a pending team membership and, without one yet, an organization invitation, as the
/// description of `PUT .../memberships/{username}` says. The REST route and the admin API both
/// add through it; who may add someone outside the organization is the caller's check.
pub fn join_or_invite(
    tx: &mut TxMut<'_>,
    source: &events::Source<'_>,
    team: &Team,
    user: &Account,
    role: TeamRole,
    now: Timestamp,
) -> Result<(), ApiError> {
    joinable(tx, team.org_id, user)?;
    if hierarchy::org_role(tx, team.org_id, user.id).is_some() {
        return change_member(tx, source, team, user, now, Some(role));
    }
    let first = tx
        .table::<team_state::TeamInvitations>()
        .get(team.id, user.id)
        .copied()
        .unwrap_or(team_state::Invitation {
            role,
            inviter: source.sender,
            created_at: now,
        });
    team_state::invite(
        tx,
        team.id,
        user.id,
        team_state::Invitation { role, ..first },
    );
    if tx.table::<Memberships>().of(team.org_id, user.id).is_none() {
        changes::put(
            tx,
            source,
            user,
            OrgRole::Member,
            MembershipState::Pending,
            now,
        )?;
    }
    Ok(())
}

pub fn change_member(
    tx: &mut TxMut<'_>,
    source: &events::Source<'_>,
    team: &Team,
    user: &Account,
    now: Timestamp,
    role: Option<TeamRole>,
) -> Result<(), ApiError> {
    set_member(tx, source, team, user, now, role, Some(team.org_id))
}

/// Takes a member who leaves the organization out of the team: the member's own private forks
/// whose access ended go, and the forks of other accounts below them stay and move up, as the
/// removal of an organization member keeps them.
pub fn leave_team(
    tx: &mut TxMut<'_>,
    source: &events::Source<'_>,
    team: &Team,
    user: &Account,
    now: Timestamp,
) -> Result<(), ApiError> {
    set_member(tx, source, team, user, now, None, None)
}

fn set_member(
    tx: &mut TxMut<'_>,
    source: &events::Source<'_>,
    team: &Team,
    user: &Account,
    now: Timestamp,
    role: Option<TeamRole>,
    cascade: Option<i64>,
) -> Result<(), ApiError> {
    if role.is_some() && hierarchy::org_role(tx, team.org_id, user.id).is_none() {
        return Err(invalid(
            "login",
            "A team member must be an active organization member",
        ));
    }
    if role.is_none() {
        team_state::uninvite(tx, &[(team.id, user.id)]);
    }
    let mut updated = team.clone();
    let old = updated
        .members
        .iter()
        .find(|member| member.user_id == user.id)
        .map(|m| m.role);
    if old == role {
        return Ok(());
    }
    updated.members.retain(|member| member.user_id != user.id);
    if let Some(role) = role {
        updated.members.push(TeamMember {
            user_id: user.id,
            role,
        });
    }
    updated.updated_at = now;
    let lost = if role.is_none() {
        changes::reached_forks(
            tx,
            team.org_id,
            &granted_repos(tx, std::slice::from_ref(team)),
            &[user.id],
        )
    } else {
        Vec::new()
    };
    tx.table_mut::<Teams>().replace(updated)?;
    match (old, role) {
        (None, Some(_)) => events::membership(tx, source, "added", team, user),
        (Some(_), None) => {
            events::membership(tx, source, "removed", team, user);
            changes::revoke_forks(tx, cascade, &lost)?;
        }
        _ => {}
    }
    Ok(())
}

fn granted_repos(tx: &Tx, teams: &[Team]) -> Vec<i64> {
    let table = tx.table::<Teams>();
    let ids: std::collections::BTreeSet<i64> = teams
        .iter()
        .flat_map(|t| std::iter::once(t).chain(hierarchy::ancestors(table, t).map(AsRef::as_ref)))
        .flat_map(|t| t.repos.iter().map(|r| r.repo_id))
        .collect();
    ids.into_iter().collect()
}

fn put_repo(
    tx: &mut TxMut<'_>,
    params: &Params,
    now: Timestamp,
    body: Value,
) -> Result<(), ApiError> {
    let input: Permission = decode(body)?;
    repo_action(
        tx,
        params,
        now,
        input.sender.as_deref(),
        Some(input.permission),
    )
}

fn remove_repo(
    tx: &mut TxMut<'_>,
    params: &Params,
    now: Timestamp,
    body: Value,
) -> Result<(), ApiError> {
    let input: Sender = decode(body)?;
    repo_action(tx, params, now, input.sender.as_deref(), None)
}

fn repo_action(
    tx: &mut TxMut<'_>,
    params: &Params,
    now: Timestamp,
    author: Option<&str>,
    role: Option<RepoRole>,
) -> Result<(), ApiError> {
    let (org, team) = lookup(tx, params)?;
    let repository = admin::repo(tx, param(params, "owner")?, param(params, "repo")?)?;
    let source = events::Source {
        org: &org,
        sender: sender(tx, &org, author)?,
    };
    change_repo(tx, &source, &team, &repository, now, role)
}

/// Whether the organization owns the repository or its direct parent, which GitHub asks of a
/// repository added to a team.
pub fn org_owns(tx: &Tx, org_id: i64, repository: &Repo) -> bool {
    repository.owner_id == org_id
        || repository
            .fork_of
            .and_then(|id| tx.table::<Repos>().get(id))
            .is_some_and(|parent| parent.owner_id == org_id)
}

pub fn change_repo(
    tx: &mut TxMut<'_>,
    source: &events::Source<'_>,
    team: &Team,
    repository: &Repo,
    now: Timestamp,
    role: Option<RepoRole>,
) -> Result<(), ApiError> {
    if role.is_some() && !org_owns(tx, team.org_id, repository) {
        return Err(invalid(
            "repository",
            "The organization must own the repository or its parent",
        ));
    }
    let mut updated = team.clone();
    let old = updated
        .repos
        .iter()
        .find(|r| r.repo_id == repository.id)
        .map(|r| r.role);
    if old == role {
        return Ok(());
    }
    updated.repos.retain(|r| r.repo_id != repository.id);
    if let Some(role) = role {
        updated.repos.push(TeamRepo {
            repo_id: repository.id,
            role,
        });
    }
    updated.updated_at = now;
    let lost = if role.is_none() {
        let members = members_below(tx, std::slice::from_ref(team));
        changes::reached_forks(tx, team.org_id, &[repository.id], &members)
    } else {
        Vec::new()
    };
    tx.table_mut::<Teams>().replace(updated.clone())?;
    let (action, changes) = match (old, role) {
        (None, Some(_)) => ("added_to_repository", None),
        (Some(_), None) => ("removed_from_repository", None),
        (Some(old), Some(_)) => ("edited", Some(repo_changes(old))),
        (None, None) => return Ok(()),
    };
    events::team(tx, source, action, &updated, Some(repository.id), changes);
    if old.is_none() {
        events::team_add(tx, source, &updated, repository.id);
    }
    changes::revoke_forks(tx, Some(team.org_id), &lost)
}

fn repo_changes(role: RepoRole) -> Map<String, Value> {
    Map::from_iter([(
        "repository".into(),
        json!({
            "permissions": { "from": { "pull": true, "push": role >= RepoRole::Write, "admin": role == RepoRole::Admin } },
        }),
    )])
}
