use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use hubdouble_model::{
    Access, Account, AccountKind, ApiError, Grant, Installation, MembershipState, OrgRole, Repo,
    RepoRole, Requirement, Scope, Team, Token, TokenKind, Visibility,
};
use hubdouble_store::{Accounts, Apps, Installations, Memberships, Repos, Teams, Tx};

use crate::contract::{Actor, Target, installation_selects};
use crate::requirement::PUBLIC_READ_PERMISSIONS;
use crate::sso::needs_sso;

const SIGNED_IN_ORG_READS: &[&str] = &["organization_events"];
const WEBHOOK_SCOPES: &[&str] = &["admin:repo_hook", "write:repo_hook", "read:repo_hook"];
const STATUS_SCOPES: &[&str] = &["repo:status", "repo_deployment"];

pub(crate) fn authorize(
    tx: &Tx,
    actor: &Actor,
    req: &Requirement,
    target: Target<'_>,
    base_url: &str,
    operation_public: bool,
) -> Result<(), ApiError> {
    match req.scope {
        Scope::Public => Ok(()),
        Scope::App => match actor {
            Actor::App { .. } => Ok(()),
            _ => Err(ApiError::new(401, "A JSON web token could not be decoded")),
        },
        Scope::Installation => match actor {
            Actor::Installation {
                token,
                installation,
                ..
            } => {
                if satisfies(req, |p| installation_level(token, installation, p)) {
                    Ok(())
                } else {
                    Err(integration_denied(req))
                }
            }
            Actor::Anonymous => Err(requires_authentication()),
            Actor::App { .. } | Actor::User { .. } => Err(integration_denied(req)),
        },
        Scope::User => match actor {
            Actor::User { token, .. } => match token.app_id {
                Some(app) if token.kind == TokenKind::User => {
                    account_permissions(tx, token, app, req)
                }
                _ => account_scopes(token, req),
            },
            Actor::Anonymous => Err(requires_authentication()),
            Actor::Installation {
                token,
                installation,
                ..
            } if on_user_account(tx, installation)
                && !(req.any_of.is_empty() && req.all_of.is_empty())
                && satisfies(req, |p| installation_level(token, installation, p)) =>
            {
                Ok(())
            }
            Actor::App { .. } | Actor::Installation { .. } => Err(integration_denied(req)),
        },
        Scope::Repo => match target {
            Target::Repo(repo) => {
                repo_access(tx, actor, req, repo, base_url, operation_public, true)
            }
            Target::Org(_) | Target::None => Err(no_target()),
        },
        Scope::Org => match target {
            Target::Org(org) => org_access(tx, actor, req, org, base_url, operation_public, true),
            Target::Repo(_) | Target::None => Err(no_target()),
        },
    }
}

fn on_user_account(tx: &Tx, installation: &Installation) -> bool {
    installation.suspended_at.is_none()
        && tx
            .table::<Accounts>()
            .get(installation.account_id)
            .is_some_and(|a| a.kind == AccountKind::User)
}

pub(crate) fn signed_in(
    actor: &Actor,
    req: &Requirement,
    operation_public: bool,
) -> Result<(), ApiError> {
    let open = match req.scope {
        Scope::Public => true,
        Scope::Repo | Scope::Org => public_read(req) && operation_public,
        Scope::App | Scope::Installation | Scope::User => false,
    };
    if open || !matches!(actor, Actor::Anonymous) {
        Ok(())
    } else {
        Err(requires_authentication())
    }
}

pub(crate) fn can_see(tx: &Tx, actor: &Actor, repo: &Repo) -> bool {
    if !repo.is_private() {
        return true;
    }
    match actor {
        Actor::Anonymous | Actor::App { .. } => false,
        Actor::Installation {
            token,
            installation,
            ..
        } => covers(installation, Some(token), repo),
        Actor::User { token, user } => {
            let token_reaches = match token.kind {
                TokenKind::Personal => holds_scope(&token.scopes, "repo"),
                _ => token
                    .app_id
                    .is_none_or(|app| app_installation(tx, token, app, repo).is_some()),
            };
            token_reaches && repo_role(tx, user.id, repo).is_some()
        }
    }
}

/// The highest role a user holds on a repository through ownership, collaboration, org
/// ownership, internal visibility or a team and its parent teams; `None` for no role. A public
/// repository's implicit read is not a role.
#[must_use]
pub fn repo_role(tx: &Tx, user_id: i64, repo: &Repo) -> Option<RepoRole> {
    if repo.owner_id == user_id {
        return Some(RepoRole::Admin);
    }
    let mut best = repo
        .collaborators
        .iter()
        .filter(|c| c.user_id == user_id)
        .map(|c| c.role)
        .max();
    let accounts = tx.table::<Accounts>();
    let is_org = |id: i64| {
        accounts
            .get(id)
            .is_some_and(|o| o.kind == AccountKind::Organization)
    };
    let owner_org = is_org(repo.owner_id).then_some(repo.owner_id);
    if owner_org.is_some() {
        let membership = tx
            .table::<Memberships>()
            .of(repo.owner_id, user_id)
            .filter(|m| m.state == MembershipState::Active);
        if let Some(m) = membership {
            if m.role == OrgRole::Admin {
                return Some(RepoRole::Admin);
            }
            if repo.visibility == Visibility::Internal {
                best = best.max(Some(RepoRole::Read));
            }
        }
    }
    let parent_org = repo
        .fork_of
        .and_then(|id| tx.table::<Repos>().get(id))
        .map(|parent| parent.owner_id)
        .filter(|&org| org != repo.owner_id && is_org(org));
    let teams = tx.table::<Teams>();
    let mut walk = ParentWalk::new(teams);
    for team in teams
        .teams_of(user_id)
        .filter(|t| owner_org == Some(t.org_id) || parent_org == Some(t.org_id))
    {
        walk.up(team, |t| {
            let role = t
                .repos
                .iter()
                .filter(|r| r.repo_id == repo.id)
                .map(|r| r.role)
                .max();
            best = best.max(role);
        });
    }
    best
}

fn parent_chain<'a>(teams: &'a Teams, start: &'a Arc<Team>) -> impl Iterator<Item = &'a Arc<Team>> {
    std::iter::successors(Some(start), move |t| t.parent_id.and_then(|p| teams.get(p)))
        .take(teams.len())
}

struct ParentWalk<'a> {
    teams: &'a Teams,
    first: Option<&'a Arc<Team>>,
    seen: HashSet<i64>,
}

impl<'a> ParentWalk<'a> {
    fn new(teams: &'a Teams) -> Self {
        ParentWalk {
            teams,
            first: None,
            seen: HashSet::new(),
        }
    }

    fn up(&mut self, start: &'a Arc<Team>, mut visit: impl FnMut(&'a Arc<Team>)) {
        let Some(first) = self.first else {
            self.first = Some(start);
            parent_chain(self.teams, start).for_each(visit);
            return;
        };
        if self.seen.is_empty() {
            self.seen
                .extend(parent_chain(self.teams, first).map(|t| t.id));
        }
        for t in parent_chain(self.teams, start) {
            if !self.seen.insert(t.id) {
                break;
            }
            visit(t);
        }
    }
}

/// The IDs of the repositories where [`repo_role`] gives `user_id` at least write, found in
/// one pass from the user's side: those it owns, those it collaborates on with write, those of
/// an organization it administers, and the write grants of its teams and their parent teams.
#[must_use]
pub fn write_repos(tx: &Tx, user_id: i64) -> BTreeSet<i64> {
    let repos = tx.table::<Repos>();
    let accounts = tx.table::<Accounts>();
    let is_org = |id: i64| {
        accounts
            .get(id)
            .is_some_and(|o| o.kind == AccountKind::Organization)
    };
    let mut ids: BTreeSet<i64> = repos.children(user_id).map(|r| r.id).collect();
    ids.extend(
        repos
            .collaborating(user_id)
            .filter(|r| {
                r.collaborators
                    .iter()
                    .any(|c| c.user_id == user_id && c.role >= RepoRole::Write)
            })
            .map(|r| r.id),
    );
    for m in tx
        .table::<Memberships>()
        .memberships_of(user_id)
        .filter(|m| m.state == MembershipState::Active && m.role == OrgRole::Admin)
        .filter(|m| is_org(m.org_id))
    {
        ids.extend(repos.children(m.org_id).map(|r| r.id));
    }
    let teams = tx.table::<Teams>();
    let mut walk = ParentWalk::new(teams);
    for team in teams.teams_of(user_id).filter(|t| is_org(t.org_id)) {
        let org = team.org_id;
        walk.up(team, |t| {
            ids.extend(
                t.repos
                    .iter()
                    .filter(|g| g.role >= RepoRole::Write)
                    .filter_map(|g| repos.get(g.repo_id))
                    .filter(|r| {
                        r.owner_id == org
                            || r.fork_of
                                .and_then(|parent| repos.get(parent))
                                .is_some_and(|parent| parent.owner_id == org)
                    })
                    .map(|r| r.id),
            );
        });
    }
    ids
}

fn repo_access(
    tx: &Tx,
    actor: &Actor,
    req: &Requirement,
    repo: &Repo,
    base_url: &str,
    operation_public: bool,
    user_role: bool,
) -> Result<(), ApiError> {
    if !reaches(tx, actor, req, repo) {
        return Err(ApiError::not_found());
    }
    let public_data = public_read(req);
    let public_read = public_data && operation_public;
    match actor {
        Actor::Anonymous if public_read => Ok(()),
        Actor::Anonymous => Err(requires_authentication()),
        Actor::App { .. } => Err(integration_denied(req)),
        Actor::Installation {
            token,
            installation,
            ..
        } => {
            let allowed = if covers(installation, Some(token), repo) {
                satisfies(req, |p| installation_level(token, installation, p))
            } else {
                public_read
            };
            if allowed {
                Ok(())
            } else if hidden(req) {
                Err(ApiError::not_found())
            } else {
                Err(integration_denied(req))
            }
        }
        Actor::User { token, user } => {
            repo_sso(tx, actor, repo, base_url)?;
            user_to_server(token, req, public_read, |app| {
                app_installation(tx, token, app, repo)
            })?;
            let public_repo = public_repo_hook_scope(token, req)
                || holds_scope(&token.scopes, "public_repo")
                    && req.scopes.iter().any(|w| STATUS_SCOPES.contains(w));
            if repo.is_private() || !public_repo {
                classic_scopes(token, req)?;
            }
            if token.kind == TokenKind::Personal
                && !is_read(req)
                && !webhook_scope(token, req)
                && !status_scope(token, req)
            {
                let wanted = if repo.is_private() {
                    &["repo"][..]
                } else {
                    &["repo", "public_repo"][..]
                };
                if !wanted.iter().any(|w| holds_scope(&token.scopes, w)) {
                    return Err(scope_denied(wanted));
                }
            }
            let held = repo_role(tx, user.id, repo)
                .or((!repo.is_private() && (public_data || !is_read(req)))
                    .then_some(RepoRole::Read));
            if held >= Some(needed_role(req)) || !user_role && held.is_some() {
                Ok(())
            } else if hidden(req) || (held.is_none() && reads_administration(req)) {
                Err(ApiError::not_found())
            } else {
                Err(user_denied(token, req))
            }
        }
    }
}

fn reaches(tx: &Tx, actor: &Actor, req: &Requirement, repo: &Repo) -> bool {
    match actor {
        Actor::User { token, user } if webhook_scope(token, req) => {
            !repo.is_private() || repo_role(tx, user.id, repo).is_some()
        }
        Actor::App { app } if req.scope == Scope::App => {
            !repo.is_private()
                || tx
                    .table::<Installations>()
                    .of(app.id, repo.owner_id)
                    .is_some_and(|i| installation_selects(i, repo))
        }
        _ => can_see(tx, actor, repo),
    }
}

pub(crate) fn redirect(
    tx: &Tx,
    actor: &Actor,
    req: &Requirement,
    repo: &Repo,
    base_url: &str,
) -> Result<(), ApiError> {
    if !reaches(tx, actor, req, repo) {
        return Err(ApiError::not_found());
    }
    repo_sso(tx, actor, repo, base_url)
}

pub(crate) fn repo_sso(
    tx: &Tx,
    actor: &Actor,
    repo: &Repo,
    base_url: &str,
) -> Result<(), ApiError> {
    match actor {
        Actor::User { user, .. } if repo.is_private() => {
            sso(tx, user, repo.owner_id, base_url, false)
        }
        _ => Ok(()),
    }
}

/// The org check of [`authorize`] without the role a user needs in the organization, for an
/// operation whose handler decides the role.
pub(crate) fn org_grant(
    tx: &Tx,
    actor: &Actor,
    req: &Requirement,
    org: &Account,
    base_url: &str,
    operation_public: bool,
) -> Result<(), ApiError> {
    org_access(tx, actor, req, org, base_url, operation_public, false)
}

/// The repository check of [`authorize`] without the repository role a user needs, for an
/// operation whose handler decides the role; the user must still see the repository.
pub(crate) fn repo_grant(
    tx: &Tx,
    actor: &Actor,
    req: &Requirement,
    repo: &Repo,
    base_url: &str,
    operation_public: bool,
) -> Result<(), ApiError> {
    repo_access(tx, actor, req, repo, base_url, operation_public, false)
}

fn org_access(
    tx: &Tx,
    actor: &Actor,
    req: &Requirement,
    org: &Account,
    base_url: &str,
    operation_public: bool,
    user_role: bool,
) -> Result<(), ApiError> {
    let public_data = public_read(req);
    let public_read = public_data && operation_public;
    match actor {
        Actor::Anonymous if public_read => Ok(()),
        Actor::Anonymous => Err(requires_authentication()),
        Actor::App { .. } => Err(integration_denied(req)),
        Actor::Installation {
            token,
            installation,
            ..
        } => {
            let allowed = if installation.account_id == org.id {
                satisfies(req, |p| installation_level(token, installation, p))
            } else {
                public_read
            };
            if allowed {
                Ok(())
            } else if hidden(req) {
                Err(ApiError::not_found())
            } else {
                Err(integration_denied(req))
            }
        }
        Actor::User { token, user } => {
            sso(tx, user, org.id, base_url, true)?;
            user_to_server(token, req, public_read, |app| {
                tx.table::<Installations>()
                    .of(app, org.id)
                    .filter(|i| i.suspended_at.is_none() && scoped_to(token, i))
                    .map(AsRef::as_ref)
            })?;
            classic_scopes(token, req)?;
            if public_data || signed_in_read(req) || !user_role {
                return Ok(());
            }
            let role = tx
                .table::<Memberships>()
                .of(org.id, user.id)
                .filter(|m| m.state == MembershipState::Active)
                .map(|m| m.role);
            let owner_grant = |g: &Grant| {
                g.access == Access::Admin
                    || g.permission == "members"
                    || g.permission.starts_with("organization_")
            };
            let needs_owner =
                req.any_of.iter().all(owner_grant) || req.all_of.iter().any(owner_grant);
            let allowed = match role {
                Some(OrgRole::Admin) => true,
                Some(OrgRole::Member) => !needs_owner,
                None => false,
            };
            if allowed {
                Ok(())
            } else if hidden(req) {
                Err(ApiError::not_found())
            } else {
                Err(user_denied(token, req))
            }
        }
    }
}

fn user_to_server<'t>(
    token: &Token,
    req: &Requirement,
    allow_uninstalled: bool,
    installation: impl FnOnce(i64) -> Option<&'t Installation>,
) -> Result<(), ApiError> {
    let Some(app) = token.app_id.filter(|_| token.kind == TokenKind::User) else {
        return Ok(());
    };
    let allowed = match installation(app) {
        Some(i) if token.installation_id.is_some() => satisfies(req, |p| {
            let granted = i.permissions.get(p).copied();
            implicit_metadata(p, token.permissions.get(p).copied().min(granted))
        }),
        Some(i) => satisfies(req, |p| implicit_metadata(p, i.permissions.get(p).copied())),
        None => allow_uninstalled,
    };
    if allowed {
        Ok(())
    } else if hidden(req) {
        Err(ApiError::not_found())
    } else {
        Err(integration_denied(req))
    }
}

fn account_permissions(
    tx: &Tx,
    token: &Token,
    app_id: i64,
    req: &Requirement,
) -> Result<(), ApiError> {
    let level = |held: &BTreeMap<String, Access>, permission: &str| {
        let named = |name| held.get(name).copied();
        implicit_metadata(
            permission,
            named(permission).max(named(other_name(permission))),
        )
    };
    let app = tx.table::<Apps>().get(app_id);
    let scoped = token.installation_id.is_some();
    let active = token.installation_id.is_none_or(|id| {
        tx.table::<Installations>()
            .get(id)
            .is_some_and(|i| i.suspended_at.is_none())
    });
    let held = |p: &str| {
        let of_app = app.and_then(|app| level(&app.permissions, p));
        if scoped {
            of_app.min(level(&token.permissions, p))
        } else {
            of_app
        }
    };
    let asks = !req.any_of.is_empty() || !req.all_of.is_empty();
    if (active || !asks) && satisfies(req, held) {
        Ok(())
    } else {
        Err(integration_denied(req))
    }
}

fn account_scopes(token: &Token, req: &Requirement) -> Result<(), ApiError> {
    if req.scopes.is_empty() || req.scopes.iter().any(|w| holds_scope(&token.scopes, w)) {
        return Ok(());
    }
    if hides_a_missing_scope(req) {
        Err(ApiError::not_found().with_header("X-Accepted-OAuth-Scopes", req.scopes.join(", ")))
    } else {
        Err(scope_denied(req.scopes))
    }
}

fn hides_a_missing_scope(req: &Requirement) -> bool {
    req.any_of.iter().any(|g| match g.permission {
        "keys" | "git_ssh_keys" | "gpg_keys" | "git_signing_ssh_public_keys" => true,
        "emails" | "email_addresses" | "blocking" => g.access == Access::Read,
        _ => false,
    })
}

/// The other name of a permission that GitHub names twice (`emails` and `email_addresses`,
/// `keys` and `git_ssh_keys`), or the name itself.
#[must_use]
pub fn other_name(permission: &str) -> &str {
    match permission {
        "emails" => "email_addresses",
        "email_addresses" => "emails",
        "keys" => "git_ssh_keys",
        "git_ssh_keys" => "keys",
        other => other,
    }
}

fn sso(
    tx: &Tx,
    user: &Account,
    org_id: i64,
    base_url: &str,
    pending: bool,
) -> Result<(), ApiError> {
    let Some(org) = tx.table::<Accounts>().get(org_id) else {
        return Ok(());
    };
    if !needs_sso(tx, user.id, org.id, pending) {
        return Ok(());
    }
    Err(ApiError::forbidden(
        "Resource protected by organization SAML enforcement. You must grant your OAuth token access to this organization.",
    )
    .with_header(
        "X-GitHub-SSO",
        format!("required; url={base_url}/orgs/{}/sso", org.login),
    ))
}

fn app_installation<'t>(
    tx: &'t Tx,
    token: &Token,
    app_id: i64,
    repo: &Repo,
) -> Option<&'t Installation> {
    tx.table::<Installations>()
        .of(app_id, repo.owner_id)
        .map(AsRef::as_ref)
        .filter(|i| {
            let scope = Some(token).filter(|t| t.installation_id.is_some());
            scoped_to(token, i) && covers(i, scope, repo)
        })
}

fn scoped_to(token: &Token, installation: &Installation) -> bool {
    token.installation_id.is_none_or(|id| id == installation.id)
}

pub(crate) fn covers(installation: &Installation, token: Option<&Token>, repo: &Repo) -> bool {
    installation.suspended_at.is_none()
        && installation_selects(installation, repo)
        && token
            .and_then(|t| t.repo_ids.as_ref())
            .is_none_or(|ids| ids.contains(&repo.id))
}

fn installation_level(
    token: &Token,
    installation: &Installation,
    permission: &str,
) -> Option<Access> {
    let granted = installation.permissions.get(permission).copied();
    let level = if token.permissions.is_empty() {
        granted
    } else {
        token.permissions.get(permission).copied().min(granted)
    };
    implicit_metadata(permission, level)
}

pub(crate) fn implicit_metadata(permission: &str, level: Option<Access>) -> Option<Access> {
    if permission == "metadata" {
        level.max(Some(Access::Read))
    } else {
        level
    }
}

fn satisfies(req: &Requirement, level: impl Fn(&str) -> Option<Access>) -> bool {
    let holds = |g: &Grant| level(g.permission).is_some_and(|l| l >= g.access);
    req.all_of.iter().all(holds) && (req.any_of.is_empty() || req.any_of.iter().any(holds))
}

fn is_read(req: &Requirement) -> bool {
    req.any_of
        .iter()
        .chain(req.all_of)
        .all(|g| g.access == Access::Read)
}

fn public_read(req: &Requirement) -> bool {
    let public =
        |g: &Grant| g.access == Access::Read && PUBLIC_READ_PERMISSIONS.contains(&g.permission);
    req.all_of.iter().all(public) && (req.any_of.is_empty() || req.any_of.iter().any(public))
}

fn signed_in_read(req: &Requirement) -> bool {
    !req.any_of.is_empty()
        && req
            .any_of
            .iter()
            .chain(req.all_of)
            .all(|g| g.access == Access::Read && SIGNED_IN_ORG_READS.contains(&g.permission))
}

fn hidden(req: &Requirement) -> bool {
    req.any_of
        .iter()
        .chain(req.all_of)
        .any(|g| matches!(g.permission, "repository_hooks" | "organization_hooks"))
}

fn reads_administration(req: &Requirement) -> bool {
    req.all_of.is_empty()
        && matches!(
            req.any_of,
            [Grant {
                permission: "administration",
                access: Access::Read
            }]
        )
}

fn role_for(g: &Grant) -> RepoRole {
    match (g.access, g.permission) {
        (_, "repository_hooks") | (Access::Admin, _) | (Access::Write, "administration") => {
            RepoRole::Admin
        }
        (Access::Read, _) | (Access::Write, "issues" | "pull_requests" | "discussions") => {
            RepoRole::Read
        }
        (Access::Write, _) => RepoRole::Write,
    }
}

fn needed_role(req: &Requirement) -> RepoRole {
    let alternative = req.any_of.iter().map(role_for).min();
    let joint = req.all_of.iter().map(role_for).max();
    alternative.max(joint).unwrap_or(RepoRole::Read)
}

fn classic_scopes(token: &Token, req: &Requirement) -> Result<(), ApiError> {
    if token.kind != TokenKind::Personal
        || req.scopes.is_empty()
        || req.scopes.iter().any(|w| holds_scope(&token.scopes, w))
    {
        Ok(())
    } else if hidden(req) {
        Err(ApiError::not_found())
    } else {
        Err(scope_denied(req.scopes))
    }
}

fn public_repo_hook_scope(token: &Token, req: &Requirement) -> bool {
    token.kind == TokenKind::Personal
        && req.scopes.iter().any(|w| WEBHOOK_SCOPES.contains(w))
        && holds_scope(&token.scopes, "public_repo")
}

fn webhook_scope(token: &Token, req: &Requirement) -> bool {
    token.kind == TokenKind::Personal
        && req
            .scopes
            .iter()
            .any(|w| WEBHOOK_SCOPES.contains(w) && holds_scope(&token.scopes, w))
}

fn status_scope(token: &Token, req: &Requirement) -> bool {
    req.scopes
        .iter()
        .any(|w| STATUS_SCOPES.contains(w) && token.scopes.iter().any(|h| h == w))
}

fn holds_scope(held: &[String], wanted: &str) -> bool {
    held.iter().any(|h| implies(h, wanted))
}

fn implies(held: &str, wanted: &str) -> bool {
    held == wanted
        || matches!(
            (held, wanted),
            (
                "repo",
                "public_repo"
                    | "repo:status"
                    | "repo_deployment"
                    | "repo:invite"
                    | "security_events"
            ) | ("admin:org", "write:org" | "read:org")
                | ("write:org", "read:org")
                | ("user", "read:user" | "user:email" | "user:follow")
                | ("admin:repo_hook", "write:repo_hook" | "read:repo_hook")
                | ("write:repo_hook", "read:repo_hook")
                | ("admin:public_key", "write:public_key" | "read:public_key")
                | ("write:public_key", "read:public_key")
                | ("admin:gpg_key", "write:gpg_key" | "read:gpg_key")
                | ("write:gpg_key", "read:gpg_key")
                | ("write:packages", "read:packages")
                | ("write:discussion", "read:discussion")
                | ("project", "read:project")
        )
}

fn accepted_permissions(req: &Requirement) -> String {
    let mut out = String::new();
    let mut set = |first: Option<&Grant>| {
        if !out.is_empty() {
            out.push_str("; ");
        }
        for (i, g) in first.into_iter().chain(req.all_of).enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{}={}", g.permission, g.access.as_str());
        }
    };
    if req.any_of.is_empty() {
        set(None);
    } else {
        req.any_of.iter().for_each(|g| set(Some(g)));
    }
    out
}

fn integration_denied(req: &Requirement) -> ApiError {
    let e = ApiError::forbidden("Resource not accessible by integration");
    if req.any_of.is_empty() && req.all_of.is_empty() {
        e
    } else {
        e.with_header("X-Accepted-GitHub-Permissions", accepted_permissions(req))
    }
}

fn user_denied(token: &Token, req: &Requirement) -> ApiError {
    if token.kind == TokenKind::User {
        return integration_denied(req);
    }
    ApiError::forbidden("Resource not accessible by personal access token")
}

fn scope_denied(wanted: &[&str]) -> ApiError {
    ApiError::forbidden("Resource not accessible by personal access token")
        .with_header("X-Accepted-OAuth-Scopes", wanted.join(", "))
}

fn requires_authentication() -> ApiError {
    ApiError::new(401, "Requires authentication")
}

fn no_target() -> ApiError {
    ApiError::internal("the operation's requirement names a target the route does not give")
}
