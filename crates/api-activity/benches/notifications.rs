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
    Account, AccountKind, ApiError, Issue, IssueState, ManualClock, Repo, SquashMergeCommitMessage,
    SquashMergeCommitTitle, Timestamp, Token, TokenKind, Visibility, node_id,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query, Registry};
use hubdouble_store::{
    Accounts, ActivityEvent, ActivityEvents, Issues, Repos, Store, StoreBuilder,
};
use serde_json::json;

const THREADS: i64 = 1_000;
const AUTHOR_ID: i64 = 1;
const COMMENTER_ID: i64 = 2;
const REPO_ID: i64 = 3;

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

fn repo() -> Repo {
    Repo {
        id: REPO_ID,
        node_id: node_id::entity(node_id::REPOSITORY, REPO_ID),
        owner_id: AUTHOR_ID,
        name: "hello".into(),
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
        has_projects: true,
        has_wiki: true,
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

fn issue(number: i64) -> Issue {
    let id = 1_000 + number;
    Issue {
        id,
        node_id: node_id::entity(node_id::ISSUE, id),
        repo_id: REPO_ID,
        number,
        title: format!("Issue {number}"),
        body: None,
        user_id: AUTHOR_ID,
        state: IssueState::Open,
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
    }
}

fn prepare(store: &Store) -> Result<Arc<Account>, ApiError> {
    store.update(|tx| {
        let author = tx
            .table_mut::<Accounts>()
            .insert(user(AUTHOR_ID, "octocat"))?;
        tx.table_mut::<Accounts>()
            .insert(user(COMMENTER_ID, "hubot"))?;
        tx.table_mut::<Repos>().insert(repo())?;
        for number in 1..=THREADS {
            tx.table_mut::<Issues>().insert(issue(number))?;
            tx.table_mut::<ActivityEvents>().insert(ActivityEvent {
                id: number,
                kind: "IssueCommentEvent",
                actor_id: COMMENTER_ID,
                repo_id: REPO_ID,
                repo_name: "octocat/hello".into(),
                org_id: None,
                payload: json!({"action": "created", "issue": {"number": number},
                                "comment": {"id": number, "body": "Same here"}}),
                public: true,
                created_at: Timestamp::SEED.plus_seconds(number),
                newest_so_far: Timestamp::SEED.plus_seconds(number),
            })?;
        }
        Ok(author)
    })
}

fn bench(c: &mut Criterion) {
    let clock = Arc::new(ManualClock::new(Timestamp::SEED.plus_seconds(THREADS)));
    let mut builder = StoreBuilder::new();
    builder.clock(clock.clone());
    let mut git = GitBuilder::new(&mut builder);
    let mut rest = Registry::new();
    hubdouble_api_activity::register(&mut Registrar {
        store: &mut builder,
        rest: &mut rest,
        gql: &mut hubdouble_gql::Registry::new(),
        git: &mut git,
        admin: &mut Admin::new(),
    });
    git.clock(clock.clone());
    let git = git.build();
    let store = builder.build();
    let user = prepare(&store).unwrap_or_else(|e| panic!("{e}"));
    let headers = HeaderMap::new();
    let body = Bytes::new();
    let urls = store
        .view(|tx| Ok(Urls::new(tx.config(), "")))
        .unwrap_or_else(|e| panic!("{e}"));
    let actor = Actor::User {
        token: Arc::new(Token {
            id: 10,
            token: "ghp_bench".into(),
            kind: TokenKind::Personal,
            user_id: Some(AUTHOR_ID),
            app_id: None,
            installation_id: None,
            repo_ids: None,
            permissions: BTreeMap::new(),
            scopes: vec!["repo".to_owned()],
            expires_at: None,
            revoked: false,
            owner_seeded: true,
            created_at: Timestamp::SEED,
        }),
        user,
    };
    let path = "/notifications";
    let route = rest
        .route(&Method::GET, path)
        .unwrap_or_else(|| panic!("{path}"));
    let entry = route.entry.unwrap_or_else(|| panic!("{path}"));

    for (name, query) in [
        ("/notifications", "per_page=50"),
        ("/notifications last page", "per_page=50&page=20"),
        (
            "/notifications since",
            "per_page=50&since=2026-01-01T00:15:00Z",
        ),
    ] {
        let query = Query::parse(query);
        c.bench_function(name, |b| {
            b.iter(|| {
                store
                    .update(|tx| {
                        let read_jobs = ReadJobs::default();
                        let mut ctx = Ctx::new(Parts {
                            operation_id: entry.operation_id,
                            path,
                            params: &route.params,
                            query: &query,
                            headers: &headers,
                            body: &body,
                            actor: black_box(&actor),
                            repo: None,
                            git: &git,
                            read_jobs: &read_jobs,
                            access: Access::Write(tx.reborrow()),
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
