use std::hint::black_box;
use std::sync::Arc;

use bytes::Bytes;
use criterion::{Criterion, criterion_group, criterion_main};
use http::{HeaderMap, Method};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_auth::Actor;
use hubdouble_git::{Git, GitBuilder, ReadJobs};
use hubdouble_gql::{Args, Ctx as GqlCtx, GqlError, Obj, Request, Resolved, Target};
use hubdouble_model::{
    Account, AccountKind, ApiError, Issue, IssueState, ManualClock, Membership, MembershipState,
    OrgRole, Repo, RepoRole, Team, TeamMember, TeamPrivacy, TeamRepo, TeamRole, Timestamp, Token,
    TokenKind, Visibility, node_id,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query, Registry, Reply};
use hubdouble_store::{
    Accounts, Counters, Issues, Memberships, Repos, Sequence, Store, StoreBuilder, Teams, TxMut,
};
use serde_json::{Value, json};

const TEAMS: &str = include_str!("../../../docs/inventory/graphql/teams.graphql");
const ACCESS: &str = include_str!("../../../docs/inventory/graphql/access.graphql");

fn account(id: i64, login: &str, kind: AccountKind, prefix: &str) -> Account {
    Account {
        id,
        node_id: node_id::entity(prefix, id),
        login: login.into(),
        kind,
        name: None,
        email: None,
        company: None,
        blog: None,
        location: None,
        bio: None,
        twitter_username: None,
        description: None,
        site_admin: false,
        verified_email: true,
        sso_enforced: false,
        app_id: None,
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

fn repository() -> Repo {
    Repo {
        id: 3,
        node_id: node_id::entity(node_id::REPOSITORY, 3),
        owner_id: 1,
        name: "demo".into(),
        description: None,
        homepage: None,
        language: None,
        topics: Vec::new(),
        visibility: Visibility::Private,
        fork_of: None,
        default_branch: "main".into(),
        archived: false,
        disabled: false,
        is_template: false,
        has_issues: true,
        has_projects: false,
        has_wiki: false,
        has_discussions: false,
        allow_merge_commit: true,
        allow_squash_merge: true,
        allow_rebase_merge: true,
        squash_merge_commit_title: hubdouble_model::SquashMergeCommitTitle::CommitOrPrTitle,
        squash_merge_commit_message: hubdouble_model::SquashMergeCommitMessage::CommitMessages,
        allow_auto_merge: false,
        delete_branch_on_merge: false,
        collaborators: Vec::new(),
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
        pushed_at: None,
    }
}

fn prepare(store: &Store) -> Result<(Actor, Arc<Repo>), ApiError> {
    store.update(|tx| {
        tx.table_mut::<Accounts>().insert(account(
            1,
            "acme",
            AccountKind::Organization,
            node_id::ORGANIZATION,
        ))?;
        let user = tx.table_mut::<Accounts>().insert(account(
            2,
            "bob",
            AccountKind::User,
            node_id::USER,
        ))?;
        let repo = tx.table_mut::<Repos>().insert(repository())?;
        tx.table_mut::<Memberships>().insert(Membership {
            id: 4,
            org_id: 1,
            user_id: 2,
            role: OrgRole::Member,
            state: MembershipState::Active,
        })?;
        for id in 1000..1100 {
            tx.table_mut::<Accounts>().insert(account(
                id,
                &format!("member-{}", 2000 - id),
                AccountKind::User,
                node_id::USER,
            ))?;
            tx.table_mut::<Memberships>().insert(Membership {
                id: id + 1000,
                org_id: 1,
                user_id: id,
                role: OrgRole::Member,
                state: MembershipState::Active,
            })?;
        }
        for id in 5..=104 {
            tx.table_mut::<Teams>().insert(Team {
                id,
                node_id: node_id::entity(node_id::TEAM, id),
                org_id: 1,
                name: format!("Team {id}"),
                slug: format!("team-{id}"),
                description: None,
                privacy: TeamPrivacy::Closed,
                notifications_enabled: true,
                parent_id: (id > 5).then_some(5),
                members: if id == 6 {
                    vec![TeamMember {
                        user_id: 2,
                        role: TeamRole::Member,
                    }]
                } else {
                    Vec::new()
                },
                repos: if id == 5 {
                    vec![TeamRepo {
                        repo_id: 3,
                        role: RepoRole::Write,
                    }]
                } else {
                    Vec::new()
                },
                created_at: Timestamp::SEED,
                updated_at: Timestamp::SEED,
            })?;
        }
        let token = Arc::new(Token {
            id: 105,
            token: "benchmark".into(),
            kind: TokenKind::Personal,
            user_id: Some(2),
            app_id: None,
            installation_id: None,
            permissions: std::collections::BTreeMap::new(),
            repo_ids: None,
            scopes: vec!["repo".into(), "read:org".into()],
            expires_at: None,
            revoked: false,
            owner_seeded: false,
            created_at: Timestamp::SEED,
        });
        Ok((Actor::User { token, user }, repo))
    })
}

fn load(tx: &mut TxMut<'_>) -> Result<(), ApiError> {
    for id in 10_000..10_200 {
        tx.table_mut::<Repos>().insert(Repo {
            id,
            node_id: node_id::entity(node_id::REPOSITORY, id),
            name: format!("repo-{id}"),
            visibility: if id % 2 == 0 {
                Visibility::Public
            } else {
                Visibility::Private
            },
            ..repository()
        })?;
    }
    for number in 1..=500 {
        let id = 20_000 + number;
        tx.table_mut::<Issues>().insert(Issue {
            id,
            node_id: node_id::entity(node_id::ISSUE, id),
            repo_id: 3,
            number,
            title: format!("Issue {number}"),
            body: None,
            user_id: 2,
            state: if number % 2 == 0 {
                IssueState::Open
            } else {
                IssueState::Closed
            },
            state_reason: None,
            locked: false,
            active_lock_reason: None,
            label_ids: Vec::new(),
            assignee_ids: Vec::new(),
            closed_by: None,
            created_at: Timestamp::SEED,
            updated_at: Timestamp::SEED,
            closed_at: None,
            last_edited_at: None,
            pull: None,
        })?;
    }
    Ok(())
}

fn chain(tx: &mut TxMut<'_>) -> Result<(), ApiError> {
    tx.table_mut::<Accounts>().insert(account(
        200,
        "chain",
        AccountKind::Organization,
        node_id::ORGANIZATION,
    ))?;
    tx.table_mut::<Accounts>()
        .insert(account(2, "bob", AccountKind::User, node_id::USER))?;
    tx.table_mut::<Accounts>()
        .insert(account(201, "carol", AccountKind::User, node_id::USER))?;
    tx.table_mut::<Memberships>().insert(Membership {
        id: 202,
        org_id: 200,
        user_id: 2,
        role: OrgRole::Member,
        state: MembershipState::Active,
    })?;
    let carol = || {
        vec![TeamMember {
            user_id: 201,
            role: TeamRole::Member,
        }]
    };
    let team = |id: i64, parent_id: Option<i64>, members: Vec<TeamMember>| Team {
        id,
        node_id: node_id::entity(node_id::TEAM, id),
        org_id: 200,
        name: format!("Team {id}"),
        slug: format!("team-{id}"),
        description: None,
        privacy: TeamPrivacy::Closed,
        notifications_enabled: true,
        parent_id,
        members,
        repos: Vec::new(),
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    };
    for id in 1_000..2_000 {
        tx.table_mut::<Teams>()
            .insert(team(id, (id > 1_000).then(|| id - 1), carol()))?;
    }
    tx.table_mut::<Teams>()
        .insert(team(3_000, None, Vec::new()))?;
    tx.table_mut::<Teams>()
        .insert(team(3_001, Some(3_000), carol()))?;
    Ok(())
}

fn server() -> (Store, Git, Registry, hubdouble_gql::Registry) {
    let mut builder = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut builder);
    let mut rest = Registry::new();
    let mut gql = hubdouble_gql::Registry::new();
    hubdouble_api_orgs::register(&mut Registrar {
        store: &mut builder,
        rest: &mut rest,
        gql: &mut gql,
        git: &mut git,
        admin: &mut Admin::new(),
    });
    gql.field("Query", "repository", gql_repository);
    gql.object::<Repo>("Repository");
    gql.object::<Account>("User");
    gql.field("User", "databaseId", gql_user_id);
    let git = git.build();
    (builder.build(), git, rest, gql)
}

fn bench(c: &mut Criterion) {
    let (store, git, rest, gql) = server();
    let (actor, repo) = prepare(&store).unwrap_or_else(|e| panic!("{e}"));
    let paths = [
        ("/orgs/acme/members/bob", ""),
        ("/orgs/acme/public_members", "per_page=100"),
        ("/organizations", "per_page=100"),
        ("/orgs/acme", ""),
        ("/orgs/acme/members", "per_page=100"),
        ("/orgs/acme/memberships/bob", ""),
        ("/user/memberships/orgs", ""),
        ("/users/bob/orgs", ""),
        ("/orgs/acme/teams", "per_page=100"),
        ("/orgs/acme/teams/team-5", ""),
        ("/orgs/acme/teams/team-5/memberships/bob", ""),
        ("/orgs/acme/teams/team-6/repos/acme/demo", ""),
        ("/repos/acme/demo/collaborators/bob/permission", ""),
    ];
    get(c, (&store, &git, &rest), (&actor, &repo), &paths);

    let (chained, chained_git, chained_rest, _) = server();
    chained.update(chain).unwrap_or_else(|e| panic!("{e}"));
    get(
        c,
        (&chained, &chained_git, &chained_rest),
        (&actor, &repo),
        &[("/orgs/chain/teams/team-3000/memberships/carol", "")],
    );

    let clock = ManualClock::new(Timestamp::SEED);
    let urls = store
        .view(|tx| Ok(Urls::new(tx.config(), "")))
        .unwrap_or_else(|e| panic!("{e}"));
    let vars = json!({"org": "acme", "login": "bob", "owner": "acme", "n0": "demo", "n1": "demo"});
    let vars = &hubdouble_gql::Variables::from(
        vars.as_object()
            .cloned()
            .unwrap_or_else(|| panic!("invalid GraphQL variables")),
    );
    for (name, query) in [("graphql/teams", TEAMS), ("graphql/access", ACCESS)] {
        c.bench_function(name, |b| {
            b.iter(|| {
                let result = hubdouble_gql::execute(
                    &gql,
                    &store,
                    &git,
                    &actor,
                    Request {
                        query,
                        operation_name: None,
                        variables: vars,
                        clock: &clock,
                        urls: &urls,
                        request_id: "",
                    },
                )
                .unwrap_or_else(|e| panic!("{e}"));
                assert!(result.errors.is_empty(), "{:?}", result.errors);
                result
            });
        });
    }
}

fn wide_world(tx: &mut TxMut<'_>) -> Result<(Actor, Arc<Repo>), ApiError> {
    let user =
        tx.table_mut::<Accounts>()
            .insert(account(2, "bob", AccountKind::User, node_id::USER))?;
    let mut last = None;
    for i in 0..100 {
        let org = 50_000 + i;
        tx.table_mut::<Accounts>().insert(account(
            org,
            &format!("org-{i}"),
            AccountKind::Organization,
            node_id::ORGANIZATION,
        ))?;
        tx.table_mut::<Memberships>().insert(Membership {
            id: org,
            org_id: org,
            user_id: 2,
            role: OrgRole::Member,
            state: MembershipState::Active,
        })?;
        for j in 0..100 {
            let id = 60_000 + i * 100 + j;
            last = Some(tx.table_mut::<Repos>().insert(Repo {
                id,
                node_id: node_id::entity(node_id::REPOSITORY, id),
                owner_id: org,
                name: format!("repo-{j}"),
                visibility: if j % 2 == 0 {
                    Visibility::Public
                } else {
                    Visibility::Private
                },
                ..repository()
            })?);
        }
        let mut team = bench_team(80_000 + i, "team", None);
        team.org_id = org;
        team.members.push(TeamMember {
            user_id: 2,
            role: TeamRole::Member,
        });
        tx.table_mut::<Teams>().insert(team)?;
    }
    let repo = last.ok_or_else(|| ApiError::internal("no repository was seeded"))?;
    Ok((
        Actor::User {
            token: owner_token(),
            user,
        },
        repo,
    ))
}

fn wide(c: &mut Criterion) {
    let (store, git, rest, _) = server();
    let (actor, repo) = store.update(wide_world).unwrap_or_else(|e| panic!("{e}"));
    get_named(
        c,
        (&store, &git, &rest),
        (&actor, &repo),
        &[(
            "GET /user/teams of 100 organizations of 100 repositories, per_page=1",
            "/user/teams",
            "per_page=1",
        )],
    );
}

fn loaded(c: &mut Criterion) {
    let (store, git, rest, _) = server();
    let (actor, repo) = prepare(&store).unwrap_or_else(|e| panic!("{e}"));
    store.update(load).unwrap_or_else(|e| panic!("{e}"));
    get_named(
        c,
        (&store, &git, &rest),
        (&actor, &repo),
        &[
            ("GET /orgs/{org} of 201 repositories", "/orgs/acme", ""),
            (
                "GET /orgs/{org}/teams/{team_slug} of 201 repositories",
                "/orgs/acme/teams/team-5",
                "",
            ),
            (
                "GET /orgs/{org}/teams/{team_slug}/repos/{owner}/{repo} of 500 issues",
                "/orgs/acme/teams/team-6/repos/acme/demo",
                "",
            ),
        ],
    );
}

fn get(
    c: &mut Criterion,
    world: (&Store, &Git, &Registry),
    who: (&Actor, &Arc<Repo>),
    paths: &[(&'static str, &str)],
) {
    let named: Vec<(&str, &'static str, &str)> = paths
        .iter()
        .map(|&(path, query)| (path, path, query))
        .collect();
    get_named(c, world, who, &named);
}

fn get_named(
    c: &mut Criterion,
    (store, git, rest): (&Store, &Git, &Registry),
    (actor, repo): (&Actor, &Arc<Repo>),
    paths: &[(&str, &'static str, &str)],
) {
    let clock = ManualClock::new(Timestamp::SEED);
    let urls = store
        .view(|tx| Ok(Urls::new(tx.config(), "")))
        .unwrap_or_else(|e| panic!("{e}"));
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::ACCEPT,
        http::HeaderValue::from_static("application/vnd.github.v3.repository+json"),
    );
    let body = Bytes::new();
    for &(name, path, query) in paths {
        let route = rest
            .route(&Method::GET, path)
            .unwrap_or_else(|| panic!("{path}"));
        let entry = route.entry.unwrap_or_else(|| panic!("{path}"));
        let query = Query::parse(query);
        c.bench_function(name, |b| {
            b.iter(|| {
                store
                    .view(|tx| {
                        let read_jobs = ReadJobs::default();
                        let mut ctx = Ctx::new(Parts {
                            operation_id: entry.operation_id,
                            path,
                            params: &route.params,
                            query: &query,
                            headers: &headers,
                            body: &body,
                            actor: black_box(actor),
                            repo: Some(repo),
                            git,
                            read_jobs: &read_jobs,
                            access: Access::Read(tx),
                            clock: &clock,
                            urls: &urls,
                        });
                        (entry.handler)(&mut ctx)
                    })
                    .unwrap_or_else(|e| panic!("{e}"))
            });
        });
    }
}

const SIZE: i64 = 1_000;

fn bench_team(id: i64, slug: &str, parent_id: Option<i64>) -> Team {
    Team {
        id,
        node_id: node_id::entity(node_id::TEAM, id),
        org_id: 1,
        name: slug.into(),
        slug: slug.into(),
        description: None,
        privacy: TeamPrivacy::Closed,
        notifications_enabled: true,
        parent_id,
        members: Vec::new(),
        repos: Vec::new(),
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

fn team_world(tx: &mut TxMut<'_>) -> Result<(Actor, Arc<Repo>), ApiError> {
    tx.table_mut::<Accounts>().insert(account(
        1,
        "acme",
        AccountKind::Organization,
        node_id::ORGANIZATION,
    ))?;
    let owner =
        tx.table_mut::<Accounts>()
            .insert(account(2, "bob", AccountKind::User, node_id::USER))?;
    tx.table_mut::<Memberships>().insert(Membership {
        id: 4,
        org_id: 1,
        user_id: 2,
        role: OrgRole::Admin,
        state: MembershipState::Active,
    })?;
    let mut big = bench_team(5, "big", Some(3));
    let mut last = None;
    for id in 1_000..1_000 + SIZE {
        tx.table_mut::<Accounts>().insert(account(
            id,
            &format!("member-{id}"),
            AccountKind::User,
            node_id::USER,
        ))?;
        tx.table_mut::<Memberships>().insert(Membership {
            id: id + 10_000,
            org_id: 1,
            user_id: id,
            role: OrgRole::Member,
            state: MembershipState::Active,
        })?;
        last = Some(tx.table_mut::<Repos>().insert(Repo {
            id: id + 10_000,
            node_id: node_id::entity(node_id::REPOSITORY, id + 10_000),
            name: format!("repo-{id}"),
            ..repository()
        })?);
        big.members.push(TeamMember {
            user_id: id,
            role: TeamRole::Member,
        });
        big.repos.push(TeamRepo {
            repo_id: id + 10_000,
            role: RepoRole::Read,
        });
    }
    for id in 1_000..1_100 {
        tx.table_mut::<Repos>().insert(Repo {
            id: id + 20_000,
            node_id: node_id::entity(node_id::REPOSITORY, id + 20_000),
            owner_id: id,
            name: format!("repo-{id}"),
            fork_of: Some(id + 10_000),
            ..repository()
        })?;
    }
    for id in 3_000..3_000 + SIZE {
        tx.table_mut::<Accounts>().insert(account(
            id,
            &format!("outsider-{id}"),
            AccountKind::User,
            node_id::USER,
        ))?;
    }
    tx.table_mut::<Teams>()
        .insert(bench_team(3, "left", None))?;
    tx.table_mut::<Teams>()
        .insert(bench_team(4, "right", None))?;
    tx.table_mut::<Teams>().insert(big)?;
    child_teams(tx)?;
    tx.table_mut::<Counters>().bump(Sequence::Id, 100_000);
    let repo = last.ok_or_else(|| ApiError::internal("no repository was seeded"))?;
    Ok((
        Actor::User {
            token: owner_token(),
            user: owner,
        },
        repo,
    ))
}

fn child_teams(tx: &mut TxMut<'_>) -> Result<(), ApiError> {
    for id in 6..6 + SIZE {
        let mut child = bench_team(id, &format!("child-{id}"), Some(5));
        child.members.push(TeamMember {
            user_id: 2,
            role: TeamRole::Member,
        });
        if id == 6 {
            child.members.push(TeamMember {
                user_id: 1_000,
                role: TeamRole::Member,
            });
        }
        tx.table_mut::<Teams>().insert(child)?;
    }
    Ok(())
}

fn owner_token() -> Arc<Token> {
    Arc::new(Token {
        id: 105,
        token: "benchmark".into(),
        kind: TokenKind::Personal,
        user_id: Some(2),
        app_id: None,
        installation_id: None,
        permissions: std::collections::BTreeMap::new(),
        repo_ids: None,
        scopes: vec!["repo".into(), "admin:org".into()],
        expires_at: None,
        revoked: false,
        owner_seeded: false,
        created_at: Timestamp::SEED,
    })
}

fn network(tx: &mut TxMut<'_>) -> Result<Arc<Repo>, ApiError> {
    let network = tx.table_mut::<Repos>().insert(Repo {
        id: 12_500,
        node_id: node_id::entity(node_id::REPOSITORY, 12_500),
        name: "network".into(),
        visibility: Visibility::Internal,
        ..repository()
    })?;
    let mut crowd = bench_team(1_501, "crowd", None);
    for id in 1_000..1_000 + SIZE {
        crowd.members.push(TeamMember {
            user_id: id,
            role: TeamRole::Member,
        });
        tx.table_mut::<Repos>().insert(Repo {
            id: id + 30_000,
            node_id: node_id::entity(node_id::REPOSITORY, id + 30_000),
            owner_id: id,
            name: "network".into(),
            fork_of: Some(network.id),
            ..repository()
        })?;
    }
    let mut solo = bench_team(1_500, "solo", None);
    solo.repos.push(TeamRepo {
        repo_id: network.id,
        role: RepoRole::Read,
    });
    tx.table_mut::<Teams>().insert(solo)?;
    crowd.repos.push(TeamRepo {
        repo_id: network.id,
        role: RepoRole::Read,
    });
    tx.table_mut::<Teams>().insert(crowd)?;
    tx.table_mut::<Accounts>().insert(account(
        9,
        "other",
        AccountKind::Organization,
        node_id::ORGANIZATION,
    ))?;
    tx.table_mut::<Memberships>().insert(Membership {
        id: 5,
        org_id: 9,
        user_id: 2,
        role: OrgRole::Admin,
        state: MembershipState::Active,
    })?;
    tx.table_mut::<Teams>().insert(Team {
        org_id: 9,
        ..bench_team(1_600, "others", None)
    })?;
    Ok(network)
}

struct TeamWorld {
    store: Store,
    git: Git,
    rest: Registry,
    actor: Actor,
    repo: Arc<Repo>,
    clock: ManualClock,
    urls: Urls,
    headers: HeaderMap,
}

impl TeamWorld {
    fn new() -> Self {
        let world = Self::seeded();
        world.invite(&["acme/teams/big"]);
        world
    }

    fn networked() -> (Self, Arc<Repo>) {
        let world = Self::seeded();
        let network = world
            .store
            .update(network)
            .unwrap_or_else(|e| panic!("{e}"));
        world.invite(&["acme/teams/big", "other/teams/others"]);
        (world, network)
    }

    fn seeded() -> Self {
        let (store, git, rest, _) = server();
        let (actor, repo) = store.update(team_world).unwrap_or_else(|e| panic!("{e}"));
        let urls = store
            .view(|tx| Ok(Urls::new(tx.config(), "")))
            .unwrap_or_else(|e| panic!("{e}"));
        Self {
            store,
            git,
            rest,
            actor,
            repo,
            clock: ManualClock::new(Timestamp::SEED),
            urls,
            headers: HeaderMap::new(),
        }
    }

    fn invite(&self, teams: &[&str]) {
        let member = Bytes::from_static(br#"{"role":"member"}"#);
        for id in 3_000..3_000 + SIZE {
            for team in teams {
                self.write(
                    &Method::PUT,
                    &format!("/orgs/{team}/memberships/outsider-{id}"),
                    &member,
                    &self.repo,
                );
            }
        }
    }

    fn write(&self, method: &Method, path: &str, body: &Bytes, repo: &Arc<Repo>) -> Reply {
        let route = self
            .rest
            .route(method, path)
            .unwrap_or_else(|| panic!("{path}"));
        let entry = route.entry.unwrap_or_else(|| panic!("{path}"));
        self.store
            .update_quiet(|tx| {
                (entry.handler)(&mut Ctx::new(Parts {
                    operation_id: entry.operation_id,
                    path,
                    params: &route.params,
                    query: &Query::default(),
                    headers: &self.headers,
                    body,
                    actor: black_box(&self.actor),
                    repo: Some(repo),
                    git: &self.git,
                    read_jobs: &ReadJobs::default(),
                    access: Access::Write(tx.reborrow()),
                    clock: &self.clock,
                    urls: &self.urls,
                }))
            })
            .unwrap_or_else(|e| panic!("{method} {path}: {e}"))
    }
}

fn team_lists(c: &mut Criterion) {
    let lists = [
        (
            "GET /orgs/{org}/teams/{team_slug}/members of 1000, per_page=100",
            "/orgs/acme/teams/big/members",
        ),
        (
            "GET /orgs/{org}/teams/{team_slug}/repos of 1000, per_page=100",
            "/orgs/acme/teams/big/repos",
        ),
        (
            "GET /orgs/{org}/teams/{team_slug}/teams of 1000, per_page=100",
            "/orgs/acme/teams/big/teams",
        ),
        (
            "GET /orgs/{org}/teams/{team_slug}/invitations of 1000, per_page=100",
            "/orgs/acme/teams/big/invitations",
        ),
        ("GET /user/teams of 1001, per_page=100", "/user/teams"),
    ];
    list(c, &TeamWorld::new(), &lists);
}

fn list(c: &mut Criterion, world: &TeamWorld, lists: &[(&str, &str)]) {
    let TeamWorld {
        store,
        git,
        rest,
        actor,
        repo,
        clock,
        urls,
        headers,
    } = world;
    let page = Query::parse("per_page=100");
    let body = Bytes::new();
    for &(name, path) in lists {
        let route = rest
            .route(&Method::GET, path)
            .unwrap_or_else(|| panic!("{path}"));
        let entry = route.entry.unwrap_or_else(|| panic!("{path}"));
        c.bench_function(name, |b| {
            b.iter(|| {
                store
                    .view(|tx| {
                        let read_jobs = ReadJobs::default();
                        (entry.handler)(&mut Ctx::new(Parts {
                            operation_id: entry.operation_id,
                            path,
                            params: &route.params,
                            query: &page,
                            headers,
                            body: &body,
                            actor: black_box(actor),
                            repo: Some(repo),
                            git,
                            read_jobs: &read_jobs,
                            access: Access::Read(tx),
                            clock,
                            urls,
                        }))
                    })
                    .unwrap_or_else(|e| panic!("{e}"))
            });
        });
    }
}

fn team_writes(c: &mut Criterion) {
    let world = TeamWorld::new();
    let write =
        |method: Method, path: &str, body: &Bytes| world.write(&method, path, body, &world.repo);
    let member = Bytes::from_static(br#"{"role":"member"}"#);
    let none = Bytes::new();
    let membership = "/orgs/acme/teams/big/memberships/member-1000";
    c.bench_function(
        "DELETE and PUT /orgs/{org}/teams/{team_slug}/memberships/{username} of 1000 repos",
        |b| {
            b.iter(|| {
                write(Method::DELETE, membership, &none);
                write(Method::PUT, membership, &member)
            });
        },
    );
    let team_repo = "/orgs/acme/teams/big/repos/acme/repo-1999";
    let read = Bytes::from_static(br#"{"permission":"pull"}"#);
    c.bench_function(
        "DELETE and PUT /orgs/{org}/teams/{team_slug}/repos/{owner}/{repo} of 1000 members",
        |b| {
            b.iter(|| {
                write(Method::DELETE, team_repo, &none);
                write(Method::PUT, team_repo, &read)
            });
        },
    );
    let moves = [
        Bytes::from_static(br#"{"parent_team_id":4}"#),
        Bytes::from_static(br#"{"parent_team_id":3}"#),
    ];
    c.bench_function(
        "PATCH /orgs/{org}/teams/{team_slug} parent move of 1000 members, repos and teams",
        |b| {
            b.iter(|| {
                write(Method::PATCH, "/orgs/acme/teams/big", &moves[0]);
                write(Method::PATCH, "/orgs/acme/teams/big", &moves[1])
            });
        },
    );
    let create = Bytes::from_static(br#"{"name":"Bench","privacy":"closed"}"#);
    c.bench_function(
        "POST and DELETE /orgs/{org}/teams in an organization of 1003 teams",
        |b| {
            b.iter(|| {
                write(Method::POST, "/orgs/acme/teams", &create);
                write(Method::DELETE, "/orgs/acme/teams/bench", &none)
            });
        },
    );
}

fn fork_network(c: &mut Criterion) {
    let (world, network) = TeamWorld::networked();
    list(
        c,
        &world,
        &[(
            "GET /orgs/{org}/teams/{team_slug}/invitations of 1000 beside another organization's 1000, per_page=100",
            "/orgs/acme/teams/big/invitations",
        )],
    );
    let none = Bytes::new();
    let read = Bytes::from_static(br#"{"permission":"pull"}"#);
    let solo = "/orgs/acme/teams/solo/repos/acme/network";
    c.bench_function(
        "DELETE and PUT /orgs/{org}/teams/{team_slug}/repos/{owner}/{repo} of no members, 1000 forks",
        |b| {
            b.iter(|| {
                world.write(&Method::DELETE, solo, &none, &network);
                world.write(&Method::PUT, solo, &read, &network)
            });
        },
    );
    let crowd = "/orgs/acme/teams/crowd/repos/acme/network";
    c.bench_function(
        "DELETE and PUT /orgs/{org}/teams/{team_slug}/repos/{owner}/{repo} of 1000 members with a fork each",
        |b| {
            b.iter(|| {
                world.write(&Method::DELETE, crowd, &none, &network);
                world.write(&Method::PUT, crowd, &read, &network)
            });
        },
    );
}

fn gql_repository(ctx: &GqlCtx<'_>, _: &Obj, args: &Args) -> Result<Resolved, GqlError> {
    let read = |name: &str| args.0.get(name).and_then(Value::as_str).unwrap_or_default();
    ctx.load(Target::Repo {
        owner: read("owner"),
        name: read("name"),
    })
}

fn gql_user_id(_: &GqlCtx<'_>, obj: &Obj, _: &Args) -> Result<Resolved, GqlError> {
    Ok(Resolved::Leaf(json!(obj.get::<Account>()?.id)))
}

criterion_group!(
    benches,
    bench,
    loaded,
    wide,
    team_lists,
    team_writes,
    fork_network
);
criterion_main!(benches);
