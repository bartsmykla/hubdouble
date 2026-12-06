use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::StatusCode;
use hubdouble_admin::Registrar;
use hubdouble_api_gitdata::account_by_email;
use hubdouble_auth::{Actor, repo_role};
use hubdouble_model::{
    Account, AccountKind, ApiError, Grant, MembershipState, OrgRole, Repo, RepoRole, Requirement,
    Scope, Team, TeamPrivacy, Token, TokenKind, Visibility,
};
use hubdouble_render::{SimpleUser, Urls, escape};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Installations, Memberships, Repos, Teams, Tx};
use serde::Serialize;

use crate::METADATA;

const TEAMS: Requirement = Requirement {
    any_of: &[Grant::read("administration")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &["public_repo", "repo"],
};

const TAGS: &str = "refs/tags/";
const LINKED_EMAILS: usize = 500;

pub(crate) fn register(r: &mut Registrar<'_>) {
    r.rest.handle("repos/list-tags", METADATA, tags);
    r.rest.handle("repos/list-teams", TEAMS, teams);
    r.rest
        .handle("repos/list-contributors", METADATA, contributors);
}

#[derive(Serialize)]
struct TagCommit {
    sha: String,
    url: String,
}

#[derive(Serialize)]
struct Tag {
    name: String,
    zipball_url: String,
    tarball_url: String,
    commit: TagCommit,
    node_id: String,
}

#[derive(Clone, Copy)]
enum Part<'a> {
    Number(&'a str),
    Word(&'a str),
}

fn parts(name: &str) -> impl Iterator<Item = Part<'_>> {
    let bytes = name.as_bytes();
    let mut at = 0;
    std::iter::from_fn(move || {
        while let Some(&first) = bytes.get(at) {
            let start = at;
            let rest = bytes.get(at + 1..).unwrap_or_default();
            if first.is_ascii_digit() {
                at += 1 + rest.iter().take_while(|b| b.is_ascii_digit()).count();
                return name
                    .get(start..at)
                    .map(|digits| Part::Number(digits.trim_start_matches('0')));
            }
            if first == b'-' || first.is_ascii_alphabetic() {
                at += 1 + rest
                    .iter()
                    .take_while(|b| **b == b'-' || b.is_ascii_alphabetic())
                    .count();
                return name.get(start..at).map(Part::Word);
            }
            at += 1;
        }
        None
    })
}

fn rank(part: Option<Part<'_>>, first: bool) -> u8 {
    match (part, first) {
        (None, true) | (Some(Part::Word(_)), false) => 0,
        (Some(Part::Number(_)), true) | (None, false) => 1,
        (Some(Part::Word(_)), true) | (Some(Part::Number(_)), false) => 2,
    }
}

/// Orders tag names as versions, as GitHub lists them. A name reads as numbers (runs of digits)
/// and words (runs of letters and `-`, also one that starts with `-`); other characters only
/// separate them. Numbers compare as numbers and words as bytes. Where the first parts differ in
/// kind, a word comes after a number; in any later place a number comes after the end of a name,
/// which comes after a word. So `v1.10.0` comes after `v1.9.0`, `go1.20` after `go1.20rc3`,
/// `v1.37.2+k3s1` after `v1.37.2-rc2+k3s1`, and `0_9_6d-beta1` after `0_9_6d`. Names that read
/// the same order as bytes.
#[must_use]
pub fn version_order(a: &str, b: &str) -> Ordering {
    let mut left = parts(a);
    let mut right = parts(b);
    let mut first = true;
    loop {
        let order = match (left.next(), right.next()) {
            (None, None) => return a.cmp(b),
            (x, y) => rank(x, first)
                .cmp(&rank(y, first))
                .then_with(|| match (x, y) {
                    (Some(Part::Number(x)), Some(Part::Number(y))) => {
                        x.len().cmp(&y.len()).then_with(|| x.cmp(y))
                    }
                    (Some(Part::Word(x)), Some(Part::Word(y))) => x.cmp(y),
                    _ => Ordering::Equal,
                }),
        };
        if order != Ordering::Equal {
            return order;
        }
        first = false;
    }
}

fn escaped_ref(name: &str) -> String {
    name.split('/')
        .map(|part| escape(part).replace("%2B", "+"))
        .collect::<Vec<_>>()
        .join("/")
}

fn tags(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let tx = ctx.tx();
    let git = ctx.git();
    let mut found: Vec<(String, String)> = git
        .refs(tx, repo.id, TAGS)
        .into_iter()
        .filter_map(|r| {
            let commit = git.peel_to_commit(tx, repo.id, r.target).ok()?;
            Some((r.name.strip_prefix(TAGS)?.to_owned(), commit.to_string()))
        })
        .collect();
    found.sort_by(|a, b| version_order(&b.0, &a.0));
    let api = format!("{}/repos/{}", ctx.urls().api, crate::full_name(tx, repo)?);
    ctx.page(&found, |(name, sha)| Tag {
        zipball_url: format!("{api}/zipball/refs/tags/{}", escaped_ref(name)),
        tarball_url: format!("{api}/tarball/refs/tags/{}", escaped_ref(name)),
        commit: TagCommit {
            url: format!("{api}/commits/{sha}"),
            sha: sha.clone(),
        },
        node_id: STANDARD.encode(format!("03:Ref{}:{TAGS}{name}", repo.id)),
        name: name.clone(),
    })
}

fn own_role(team: &Team, repo_id: i64) -> Option<RepoRole> {
    team.repos
        .iter()
        .filter(|r| r.repo_id == repo_id)
        .map(|r| r.role)
        .max()
}

fn team_role(
    teams: &Teams,
    team: &Team,
    repo_id: i64,
    inherited: bool,
    known: &mut HashMap<i64, Option<RepoRole>>,
) -> Option<RepoRole> {
    if !inherited {
        return own_role(team, repo_id);
    }
    let mut chain: Vec<&Team> = Vec::new();
    let mut in_chain = HashSet::new();
    let mut above = None;
    let mut current = Some(team);
    while let Some(t) = current {
        if let Some(&role) = known.get(&t.id) {
            above = role;
            break;
        }
        if !in_chain.insert(t.id) {
            return chain.iter().filter_map(|c| own_role(c, repo_id)).max();
        }
        chain.push(t);
        current = t.parent_id.and_then(|p| teams.get(p)).map(AsRef::as_ref);
    }
    for t in chain.into_iter().rev() {
        above = above.max(own_role(t, repo_id));
        known.insert(t.id, above);
    }
    above
}

fn permission(role: RepoRole) -> &'static str {
    match role {
        RepoRole::Read => "pull",
        RepoRole::Triage => "triage",
        RepoRole::Write => "push",
        RepoRole::Maintain => "maintain",
        RepoRole::Admin => "admin",
    }
}

fn app_reaches(tx: &Tx, token: &Token, org_id: i64) -> bool {
    let Some(app) = token.app_id.filter(|_| token.kind == TokenKind::User) else {
        return true;
    };
    tx.table::<Installations>()
        .of(app, org_id)
        .is_some_and(|i| {
            i.suspended_at.is_none() && token.installation_id.is_none_or(|id| id == i.id)
        })
}

pub(crate) enum Viewer {
    All,
    Member(i64),
    Outside,
}

impl Viewer {
    pub(crate) fn of(tx: &Tx, actor: &Actor, org_id: i64) -> Viewer {
        let user = match actor {
            Actor::User { token, .. } if !app_reaches(tx, token, org_id) => {
                return Viewer::Outside;
            }
            Actor::User { user, .. } => user,
            Actor::Installation { installation, .. } if installation.account_id == org_id => {
                return Viewer::All;
            }
            Actor::Installation { .. } | Actor::Anonymous | Actor::App { .. } => {
                return Viewer::Outside;
            }
        };
        let membership = tx
            .table::<Memberships>()
            .of(org_id, user.id)
            .filter(|m| m.state == MembershipState::Active);
        match membership.map(|m| m.role) {
            Some(OrgRole::Admin) => Viewer::All,
            Some(OrgRole::Member) => Viewer::Member(user.id),
            None => Viewer::Outside,
        }
    }

    pub(crate) fn sees(&self, team: &Team) -> bool {
        match self {
            Viewer::All => true,
            Viewer::Member(id) => {
                team.privacy == TeamPrivacy::Closed || team.members.iter().any(|m| m.user_id == *id)
            }
            Viewer::Outside => false,
        }
    }
}

fn organizations<'t>(tx: &'t Tx, repo: &Repo) -> Vec<&'t Arc<Account>> {
    let accounts = tx.table::<Accounts>();
    let parent = repo
        .fork_of
        .and_then(|id| tx.table::<Repos>().get(id))
        .map(|p| p.owner_id)
        .filter(|id| *id != repo.owner_id);
    [Some(repo.owner_id), parent]
        .into_iter()
        .flatten()
        .filter_map(|id| accounts.get(id))
        .filter(|a| a.kind == AccountKind::Organization)
        .collect()
}

/// Whether `user_id` has a role on `repo` that does not come from a direct collaborator grant:
/// as an owner of the organization, through its internal visibility, or through a team of
/// the organization or of the organization of the fork's parent.
pub(crate) fn through_organization(tx: &Tx, user_id: i64, repo: &Repo) -> bool {
    let table = tx.table::<Teams>();
    let mut known = HashMap::new();
    organizations(tx, repo).into_iter().any(|org| {
        let membership = tx
            .table::<Memberships>()
            .of(org.id, user_id)
            .filter(|m| m.state == MembershipState::Active && org.id == repo.owner_id);
        membership
            .is_some_and(|m| m.role == OrgRole::Admin || repo.visibility == Visibility::Internal)
            || table.children(org.id).any(|team| {
                team.members.iter().any(|m| m.user_id == user_id)
                    && team_role(table, team, repo.id, true, &mut known).is_some()
            })
    })
}

#[derive(Clone, Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the five members of GitHub's team permissions object"
)]
struct TeamPermissions {
    pull: bool,
    triage: bool,
    push: bool,
    maintain: bool,
    admin: bool,
}

#[derive(Clone, Serialize)]
struct RepositoryTeam {
    #[serde(flatten)]
    team: hubdouble_render::Team,
    permissions: TeamPermissions,
    access_source: &'static str,
}

fn teams(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let tx = ctx.tx();
    if let Actor::User { user, .. } = ctx.actor()
        && repo_role(tx, user.id, repo) < Some(RepoRole::Admin)
    {
        return Err(ApiError::not_found());
    }
    crate::require_org_sso(tx, ctx.actor(), repo)?;
    let urls = ctx.urls();
    let table = tx.table::<Teams>();
    let mut with_access: Vec<RepositoryTeam> = Vec::new();
    let mut known = HashMap::new();
    for org in organizations(tx, repo) {
        if crate::lacks_sso(tx, ctx.actor(), org) {
            continue;
        }
        let viewer = Viewer::of(tx, ctx.actor(), org.id);
        for team in table.children(org.id).filter(|t| viewer.sees(t)) {
            let Some(role) = team_role(table, team, repo.id, repo.is_private(), &mut known) else {
                continue;
            };
            let parent = team
                .parent_id
                .and_then(|p| table.get(p))
                .filter(|p| viewer.sees(p));
            let mut out = hubdouble_render::Team::new(urls, team, org, parent.map(AsRef::as_ref));
            out.team.permission = permission(role);
            with_access.push(RepositoryTeam {
                team: out,
                permissions: TeamPermissions {
                    pull: true,
                    triage: role >= RepoRole::Triage,
                    push: role >= RepoRole::Write,
                    maintain: role >= RepoRole::Maintain,
                    admin: role >= RepoRole::Admin,
                },
                access_source: "direct",
            });
        }
    }
    ctx.page(&with_access, Clone::clone)
}

#[derive(Serialize)]
#[serde(untagged)]
enum Contributor {
    Account {
        #[serde(flatten)]
        user: SimpleUser,
        contributions: usize,
    },
    Anonymous {
        email: String,
        name: String,
        #[serde(rename = "type")]
        kind: &'static str,
        contributions: usize,
    },
}

enum Author<'t> {
    Account(&'t Arc<Account>),
    Anonymous { email: String, name: String },
}

fn linked_account<'t>(tx: &'t Tx, email: &str) -> Option<&'t Arc<Account>> {
    let numbered = email
        .strip_suffix("@users.noreply.github.com")
        .and_then(|local| local.split_once('+'));
    let account = match numbered {
        Some((id, _)) => id
            .parse()
            .ok()
            .and_then(|id| tx.table::<Accounts>().get(id)),
        None => account_by_email(tx, email),
    };
    account.filter(|a| a.kind != AccountKind::Organization)
}

fn author<'t>(account: Option<&'t Arc<Account>>, commit: &hubdouble_git::Commit) -> Author<'t> {
    match account {
        Some(account) => Author::Account(account),
        None => Author::Anonymous {
            email: commit.author.email.clone(),
            name: commit.author.name.clone(),
        },
    }
}

fn authors<'t>(
    tx: &'t Tx,
    commits: &[(hubdouble_git::ObjectId, Arc<hubdouble_git::Commit>)],
) -> Vec<(Author<'t>, usize)> {
    let mut by_email: HashMap<String, usize> = HashMap::new();
    let mut by_account: HashMap<i64, usize> = HashMap::new();
    let mut found: Vec<(Author<'t>, usize)> = Vec::new();
    for (_, commit) in commits {
        let email = commit.author.email.to_lowercase();
        let known = by_email.get(&email).copied();
        let at = known.unwrap_or_else(|| {
            let account = (by_email.len() < LINKED_EMAILS)
                .then(|| linked_account(tx, &email))
                .flatten();
            let at = account
                .and_then(|a| by_account.get(&a.id).copied())
                .unwrap_or(found.len());
            if at == found.len() {
                found.push((author(account, commit), 0));
            }
            if let Some(a) = account {
                by_account.insert(a.id, at);
            }
            by_email.insert(email, at);
            at
        });
        found[at].1 += 1;
    }
    found.sort_by_key(|(_, contributions)| std::cmp::Reverse(*contributions));
    found
}

fn render(urls: &Urls, author: &Author<'_>, contributions: usize) -> Contributor {
    match author {
        Author::Account(account) => Contributor::Account {
            user: SimpleUser::new(urls, account),
            contributions,
        },
        Author::Anonymous { email, name } => Contributor::Anonymous {
            email: email.clone(),
            name: name.clone(),
            kind: "Anonymous",
            contributions,
        },
    }
}

fn contributors(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let tx = ctx.tx();
    let git = ctx.git();
    let branch = format!("refs/heads/{}", repo.default_branch);
    let Ok(head) = git.resolve_ref(tx, repo.id, &branch) else {
        return Ok(Reply::empty().status(StatusCode::NO_CONTENT));
    };
    let commits = git.log(tx, repo.id, head, false, usize::MAX)?;
    let anonymous = matches!(ctx.query().get("anon"), Some("1" | "true"));
    let found: Vec<(Author<'_>, usize)> = authors(tx, &commits)
        .into_iter()
        .filter(|(author, _)| anonymous || matches!(author, Author::Account(_)))
        .collect();
    let urls = ctx.urls();
    ctx.page(&found, |(author, contributions)| {
        render(urls, author, *contributions)
    })
}
