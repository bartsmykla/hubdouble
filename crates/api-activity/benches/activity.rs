use std::collections::BTreeMap;
use std::hint::black_box;
use std::sync::Arc;

use bytes::Bytes;
use criterion::{Criterion, criterion_group, criterion_main};
use http::{HeaderMap, Method};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_auth::Actor;
use hubdouble_git::{GitBuilder, ReadJobs};
use hubdouble_model::{
    Account, AccountKind, ApiError, ManualClock, Repo, RepoRole, SquashMergeCommitMessage,
    SquashMergeCommitTitle, Team, TeamMember, TeamPrivacy, TeamRepo, TeamRole, Timestamp, Token,
    TokenKind, Visibility, node_id,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query, Registry};
use hubdouble_store::{Accounts, ActivityEvent, ActivityEvents, Repos, Store, StoreBuilder, Teams};
use serde_json::json;

fn user(id: i64, login: &str) -> Account {
    Account {
        id,
        node_id: node_id::entity(node_id::USER, id),
        login: login.into(),
        kind: AccountKind::User,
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

fn repository(id: i64) -> Repo {
    Repo {
        id,
        node_id: node_id::entity(node_id::REPOSITORY, id),
        owner_id: 2,
        name: format!("repo-{id}"),
        description: None,
        homepage: None,
        language: None,
        topics: Vec::new(),
        visibility: Visibility::Public,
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
        squash_merge_commit_title: SquashMergeCommitTitle::CommitOrPrTitle,
        squash_merge_commit_message: SquashMergeCommitMessage::CommitMessages,
        allow_auto_merge: false,
        delete_branch_on_merge: false,
        collaborators: Vec::new(),
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
        pushed_at: None,
    }
}

const PLAIN_FEED: (i64, i64, i64, bool) = (1, 1_000, 1_000, true);

fn plain(store: &Store) -> Result<(), ApiError> {
    store.update(|tx| {
        tx.table_mut::<Accounts>().insert(user(1, "octocat"))?;
        let mut events = tx.table_mut::<ActivityEvents>();
        for id in 0..PLAIN_FEED.1 {
            events.insert(ActivityEvent {
                id: 100 + id,
                kind: "IssuesEvent",
                actor_id: 1,
                repo_id: 2,
                repo_name: "octocat/hello".into(),
                org_id: None,
                payload: json!({"action": "opened", "issue": {"number": id}}),
                public: id % 4 != 0,
                created_at: Timestamp::SEED,
                newest_so_far: Timestamp::SEED,
            })?;
        }
        Ok(())
    })
}

fn prepare(
    store: &Store,
    (repos, count, recent, public): (i64, i64, i64, bool),
    team: bool,
) -> Result<(), ApiError> {
    let expired = Timestamp::SEED.plus_seconds(-ActivityEvent::RETENTION_SECONDS - 1);
    store.update(|tx| {
        tx.table_mut::<Accounts>().insert(user(1, "octocat"))?;
        tx.table_mut::<Accounts>().insert(user(2, "hubot"))?;
        for (id, login) in [(3, "acme"), (4, "empty")] {
            tx.table_mut::<Accounts>().insert(Account {
                kind: AccountKind::Organization,
                ..user(id, login)
            })?;
        }
        for repo in 0..repos {
            let owner_id = if team { 3 } else { 2 };
            tx.table_mut::<Repos>().insert(Repo {
                owner_id,
                ..repository(1_000 + repo)
            })?;
        }
        if team {
            tx.table_mut::<Teams>().insert(Team {
                id: 9,
                node_id: node_id::entity(node_id::TEAM, 9),
                org_id: 3,
                name: "pushers".into(),
                slug: "pushers".into(),
                description: None,
                privacy: TeamPrivacy::Closed,
                notifications_enabled: true,
                parent_id: None,
                members: vec![TeamMember {
                    user_id: 1,
                    role: TeamRole::Member,
                }],
                repos: (0..repos)
                    .map(|repo| TeamRepo {
                        repo_id: 1_000 + repo,
                        role: RepoRole::Write,
                    })
                    .collect(),
                created_at: Timestamp::SEED,
                updated_at: Timestamp::SEED,
            })?;
        }
        let mut events = tx.table_mut::<ActivityEvents>();
        for id in 0..count {
            let repo_id = 1_000 + id % repos;
            let created_at = if id >= count - recent {
                Timestamp::SEED
            } else {
                expired
            };
            events.insert(ActivityEvent {
                id: 100 + id,
                kind: "IssuesEvent",
                actor_id: 1,
                repo_id,
                repo_name: format!("hubot/repo-{repo_id}"),
                org_id: Some(3),
                payload: json!({"action": "opened", "issue": {"number": id}}),
                public: public && id % 4 != 0,
                created_at,
                newest_so_far: created_at,
            })?;
        }
        Ok(())
    })
}

fn octocat() -> Actor {
    Actor::User {
        user: Arc::new(user(1, "octocat")),
        token: Arc::new(Token {
            id: 5,
            token: String::new(),
            kind: TokenKind::Personal,
            app_id: None,
            installation_id: None,
            user_id: Some(1),
            repo_ids: None,
            permissions: BTreeMap::new(),
            scopes: vec!["repo".into(), "read:org".into()],
            expires_at: None,
            revoked: false,
            owner_seeded: false,
            created_at: Timestamp::SEED,
        }),
    }
}

fn bench(c: &mut Criterion) {
    let anonymous = Actor::Anonymous;
    let own = ["/events", "/users/octocat/events/public"];
    feeds(c, PLAIN_FEED, &anonymous, &own);
    feeds(c, (1, 100_000, 100_000, true), &anonymous, &own);
    feeds(
        c,
        (1, 100_000, 100_000, true),
        &anonymous,
        &["/orgs/acme/events", "/orgs/empty/events"],
    );
    feeds(c, (1, 100_000, 400, true), &anonymous, &["/events"]);
    feeds(c, (1, 100_000, 100, true), &anonymous, &["/events"]);
    feeds(c, (1, 100_000, 0, false), &anonymous, &["/events"]);
    feeds(
        c,
        (1, 100_000, 100_000, false),
        &anonymous,
        &[
            "/events",
            "/orgs/acme/events",
            "/users/octocat/events/public",
        ],
    );
    feeds(
        c,
        (1, 100_000, 100_000, false),
        &octocat(),
        &["/users/octocat/events", "/users/octocat/events/orgs/acme"],
    );
    feeds(
        c,
        (1_000, 100_000, 100_000, true),
        &anonymous,
        &["/users/hubot/received_events/public"],
    );
    feeds(
        c,
        (100_000, 100_000, 100_000, true),
        &anonymous,
        &["/users/octocat/received_events/public"],
    );
    feeds_with(
        c,
        (10_000, 0, 0, true),
        true,
        &anonymous,
        &["/users/octocat/received_events/public"],
    );
}

fn feeds(c: &mut Criterion, world: (i64, i64, i64, bool), actor: &Actor, paths: &[&str]) {
    feeds_with(c, world, false, actor, paths);
}

fn feeds_with(
    c: &mut Criterion,
    (repos, count, recent, public): (i64, i64, i64, bool),
    team: bool,
    actor: &Actor,
    paths: &[&str],
) {
    let mut builder = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut builder);
    let mut rest = Registry::new();
    hubdouble_api_activity::register(&mut Registrar {
        store: &mut builder,
        rest: &mut rest,
        gql: &mut hubdouble_gql::Registry::new(),
        git: &mut git,
        admin: &mut Admin::new(),
    });
    let clock = Arc::new(ManualClock::new(Timestamp::SEED));
    git.clock(clock.clone());
    let git = git.build();
    let store = builder.build();
    let world = (repos, count, recent, public);
    if world == PLAIN_FEED {
        plain(&store)
    } else {
        prepare(&store, world, team)
    }
    .unwrap_or_else(|e| panic!("{e}"));
    let headers = HeaderMap::new();
    let body = Bytes::new();
    let query = Query::parse("per_page=100");
    let urls = store
        .view(|tx| Ok(Urls::new(tx.config(), "")))
        .unwrap_or_else(|e| panic!("{e}"));
    for &path in paths {
        let route = rest
            .route(&Method::GET, path)
            .unwrap_or_else(|| panic!("{path}"));
        let entry = route.entry.unwrap_or_else(|| panic!("{path}"));
        let events = if public { "events" } else { "private events" };
        let name = if (repos, count, recent, public) == PLAIN_FEED {
            path.to_owned()
        } else if recent == 0 {
            format!("{path} of {count} expired {events}")
        } else if recent < count {
            format!("{path} of {count} {events}, all but the newest {recent} expired")
        } else {
            format!("{path} of {count} {events}")
        };
        let name = match (repos > 1, team) {
            (true, true) => format!("{name} in {repos} repositories that one team grants"),
            (true, false) => format!("{name} in {repos} repositories"),
            (false, _) => name,
        };
        c.bench_function(&name, |b| {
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
                            repo: None,
                            git: &git,
                            read_jobs: &read_jobs,
                            access: Access::Read(tx),
                            clock: clock.as_ref(),
                            urls: &urls,
                        });
                        (entry.handler)(&mut ctx)
                    })
                    .unwrap_or_else(|e| panic!("{e}"))
            });
        });
    }
}

criterion_group!(benches, bench);
criterion_main!(benches);
