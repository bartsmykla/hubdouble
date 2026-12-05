use std::collections::BTreeSet;

use hubdouble_model::{Account, IssueState, Repo, RepoRole, Team as ModelTeam, Timestamp};
use hubdouble_render::{
    OrganizationSimple, RepoPermissions, Repository, SimpleUser, Team, TeamSimple, Urls,
};
use hubdouble_rest::Ctx;
use hubdouble_store::{Issues, Repos, Teams, Tx};
use serde::Serialize;

use crate::OrgSettings;
use crate::hierarchy::{TeamViewer, ancestors, descendants};
use crate::team_state::{TeamPermissions, legacy_permission};

pub fn team_simple(tx: &Tx, urls: &Urls, t: &ModelTeam, org: &Account) -> TeamSimple {
    let mut rendered = TeamSimple::new(urls, t, org);
    rendered.permission = legacy_permission(tx.table::<TeamPermissions>().of(t.id));
    rendered
}

pub fn team(ctx: &Ctx<'_>, org: &Account, t: &ModelTeam, viewer: TeamViewer) -> Team {
    let tx = ctx.tx();
    let parent = ancestors(tx.table::<Teams>(), t)
        .next()
        .filter(|parent| viewer.can_see(parent));
    Team {
        team: team_simple(tx, ctx.urls(), t, org),
        parent: parent.map(|parent| team_simple(tx, ctx.urls(), parent, org)),
    }
}

#[derive(Serialize)]
pub struct FullTeam<'a> {
    #[serde(flatten)]
    team: Team,
    created_at: Timestamp,
    updated_at: Timestamp,
    members_count: usize,
    repos_count: usize,
    organization: TeamOrganization<'a>,
}

#[derive(Serialize)]
struct TeamOrganization<'a> {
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
    html_url: String,
    has_organization_projects: bool,
    has_repository_projects: bool,
    public_repos: usize,
    public_gists: usize,
    followers: usize,
    following: usize,
    created_at: Timestamp,
    updated_at: Timestamp,
    archived_at: Option<Timestamp>,
    #[serde(rename = "type")]
    kind: &'static str,
}

pub fn full_team<'a>(ctx: &Ctx<'_>, org: &'a Account, t: &ModelTeam) -> FullTeam<'a> {
    let public = public_repos(ctx.tx(), org.id);
    full_team_as(
        ctx,
        org,
        t,
        TeamViewer::new(ctx.tx(), ctx.actor(), org.id),
        public,
    )
}

/// The number of public repositories that the organization `org_id` owns, as the
/// `organization.public_repos` of a full team shows it.
pub fn public_repos(tx: &Tx, org_id: i64) -> usize {
    tx.table::<Repos>()
        .children(org_id)
        .filter(|r| !r.is_private())
        .count()
}

/// [`full_team`] with the parent shown as `viewer` sees it and `public_repos`, the
/// organization's [`public_repos`], counted once by a caller that renders many teams.
pub fn full_team_as<'a>(
    ctx: &Ctx<'_>,
    org: &'a Account,
    t: &ModelTeam,
    viewer: TeamViewer,
    public_repos: usize,
) -> FullTeam<'a> {
    let teams = ctx.tx().table::<Teams>();
    let members: BTreeSet<_> = std::iter::once(t)
        .chain(descendants(teams, t).map(AsRef::as_ref))
        .flat_map(|other| other.members.iter().map(|m| m.user_id))
        .collect();
    let stored = ctx.tx().table::<Repos>();
    let repos: BTreeSet<_> = std::iter::once(t)
        .chain(ancestors(teams, t).map(AsRef::as_ref))
        .flat_map(|other| other.repos.iter().map(|r| r.repo_id))
        .filter(|id| {
            stored
                .get(*id)
                .is_some_and(|repo| crate::admin_teams::org_owns(ctx.tx(), t.org_id, repo))
        })
        .collect();
    let (organization_projects, repository_projects) =
        ctx.tx().table::<OrgSettings>().projects(org.id);
    FullTeam {
        team: team(ctx, org, t, viewer),
        created_at: t.created_at,
        updated_at: t.updated_at,
        members_count: members.len(),
        repos_count: repos.len(),
        organization: TeamOrganization {
            org: OrganizationSimple::new(ctx.urls(), org),
            name: org.name.as_deref(),
            company: org.company.as_deref(),
            blog: org.blog.as_deref(),
            location: org.location.as_deref(),
            email: org.email.as_deref(),
            twitter_username: org.twitter_username.as_deref(),
            is_verified: false,
            html_url: format!("{}/{}", ctx.urls().web, org.login),
            has_organization_projects: organization_projects,
            has_repository_projects: repository_projects,
            public_repos,
            public_gists: 0,
            followers: 0,
            following: 0,
            created_at: org.created_at,
            updated_at: org.updated_at,
            archived_at: None,
            kind: "Organization",
        },
    }
}

#[derive(Serialize)]
pub struct TeamRepository {
    #[serde(flatten)]
    pub rendered: Repository,
    pub role_name: &'static str,
}

/// A repository with the permissions that a team gives on it.
pub fn team_repository(
    tx: &Tx,
    urls: &Urls,
    repo: &Repo,
    owner: &Account,
    role: RepoRole,
) -> TeamRepository {
    let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    let mut rendered = Repository::new(urls, repo, owner);
    let forks = count(tx.table::<Repos>().fork_count(repo.id));
    let open = count(
        tx.table::<Issues>()
            .in_repo(repo.id)
            .filter(|i| i.state == IssueState::Open)
            .count(),
    );
    rendered.forks_count = forks;
    rendered.forks = forks;
    rendered.open_issues_count = open;
    rendered.open_issues = open;
    rendered.permissions = Some(RepoPermissions::of(role));
    TeamRepository {
        rendered,
        role_name: role.as_str(),
    }
}

/// GitHub's `team-member`: a member of a team, with the role and whether the membership comes
/// only through a child team.
#[derive(Serialize)]
pub struct TeamMemberView {
    #[serde(flatten)]
    pub user: SimpleUser,
    pub role: &'static str,
    pub inherited: bool,
}

#[derive(Serialize)]
pub struct RepositoryPermission {
    permission: &'static str,
    role_name: &'static str,
    user: Collaborator,
}

#[derive(Serialize)]
struct Collaborator {
    #[serde(flatten)]
    user: SimpleUser,
    role_name: &'static str,
    permissions: RepoPermissions,
}

pub fn base_role(role: Option<RepoRole>) -> &'static str {
    match role {
        Some(RepoRole::Admin) => "admin",
        Some(RepoRole::Maintain | RepoRole::Write) => "write",
        Some(RepoRole::Triage | RepoRole::Read) => "read",
        None => "none",
    }
}

pub fn collaborator(
    urls: &Urls,
    account: &Account,
    role: Option<RepoRole>,
) -> RepositoryPermission {
    let role_name = role.map_or("", RepoRole::as_str);
    RepositoryPermission {
        permission: base_role(role),
        role_name,
        user: Collaborator {
            user: SimpleUser::new(urls, account),
            role_name,
            permissions: role.map_or(
                RepoPermissions {
                    pull: false,
                    triage: false,
                    push: false,
                    maintain: false,
                    admin: false,
                },
                RepoPermissions::of,
            ),
        },
    }
}
