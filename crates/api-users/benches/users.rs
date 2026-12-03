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
use hubdouble_store::{Accounts, Issues, Repos, Store, StoreBuilder, Tokens};

const REPO: i64 = 10;
const FIRST_ISSUE: i64 = 100;
const ISSUES: i64 = 5_000;
const LAST_ISSUE: i64 = FIRST_ISSUE + ISSUES - 1;
const OTHER_AUTHOR: i64 = 3;

fn issues(store: &Store) -> Result<(), ApiError> {
    store.update(|tx| {
        tx.table_mut::<Repos>().insert(Repo {
            id: REPO,
            node_id: node_id::entity(node_id::REPOSITORY, REPO),
            owner_id: 1,
            name: "notes".into(),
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
        })?;
        for n in 0..ISSUES {
            let id = FIRST_ISSUE + n;
            tx.table_mut::<Issues>().insert(Issue {
                id,
                node_id: node_id::entity(node_id::ISSUE, id),
                repo_id: REPO,
                number: n + 1,
                title: "an issue".into(),
                body: None,
                user_id: if id == LAST_ISSUE { 1 } else { OTHER_AUTHOR },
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
            })?;
        }
        Ok(())
    })
}

fn prepare(store: &Store) -> Result<Actor, ApiError> {
    let now = Timestamp::SEED;
    store.update(|tx| {
        let user = tx.table_mut::<Accounts>().insert(Account {
            id: 1,
            node_id: node_id::entity(node_id::USER, 1),
            login: "octocat".into(),
            kind: AccountKind::User,
            name: Some("The Octocat".into()),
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
            created_at: now,
            updated_at: now,
        })?;
        let token = tx.table_mut::<Tokens>().insert(Token {
            id: 2,
            token: "ghu_bench".into(),
            kind: TokenKind::User,
            app_id: None,
            installation_id: None,
            user_id: Some(1),
            repo_ids: None,
            permissions: std::collections::BTreeMap::new(),
            scopes: Vec::new(),
            expires_at: None,
            revoked: false,
            owner_seeded: false,
            created_at: now,
        })?;
        Ok(Actor::User { token, user })
    })
}

fn bench(c: &mut Criterion) {
    let mut builder = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut builder);
    let mut rest = Registry::new();
    hubdouble_api_users::register(&mut Registrar {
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
    let actor = prepare(&store).unwrap_or_else(|e| panic!("{e}"));
    issues(&store).unwrap_or_else(|e| panic!("{e}"));
    let headers = HeaderMap::new();
    let body = Bytes::new();
    let urls = store
        .view(|tx| Ok(Urls::new(tx.config(), "")))
        .unwrap_or_else(|e| panic!("{e}"));
    let first_issue = format!("subject_type=issue&subject_id={LAST_ISSUE}");

    for (path, query) in [
        ("/user", ""),
        ("/users/octocat", ""),
        ("/user/1", ""),
        ("/users", ""),
        ("/users/octocat/followers", ""),
        ("/users/octocat/social_accounts", ""),
        ("/users/octocat/hovercard", ""),
        ("/users/octocat/hovercard", first_issue.as_str()),
    ] {
        let query = Query::parse(query);
        let name = if query.iter().next().is_some() {
            format!("{path} of a first issue after {} of others", ISSUES - 1)
        } else {
            path.to_owned()
        };
        let route = rest
            .route(&Method::GET, path)
            .unwrap_or_else(|| panic!("{path}"));
        let entry = route.entry.unwrap_or_else(|| panic!("{path}"));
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
                            actor: black_box(&actor),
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
