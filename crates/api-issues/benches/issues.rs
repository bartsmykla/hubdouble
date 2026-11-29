#![expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]

use std::collections::BTreeMap;
use std::hint::black_box;
use std::sync::Arc;

use bytes::Bytes;
use criterion::{Criterion, criterion_group, criterion_main};
use http::{HeaderMap, Method};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_api_issues::{comment_view, issue_view};
use hubdouble_auth::Actor;
use hubdouble_git::{EntryMode, FileChange, Git, GitBuilder, ReadJobs, Signature};
use hubdouble_model::{
    Account, AccountKind, Config, Issue, IssueComment, IssueState, ManualClock, Repo, Timestamp,
    Token, TokenKind, Visibility, node_id,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query, Registry};
use hubdouble_store::{Accounts, IssueComments, Issues, Repos, Store, StoreBuilder};

const OWNER: i64 = 1;
const REPO: i64 = 2;
const ISSUE: i64 = 3;
const COMMENTS: i64 = 30;

fn account(id: i64, login: &str) -> Account {
    Account {
        id,
        node_id: node_id::entity(node_id::USER, id),
        login: login.to_owned(),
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
        id: REPO,
        node_id: node_id::entity(node_id::REPOSITORY, REPO),
        owner_id: OWNER,
        name: "public".to_owned(),
        description: None,
        homepage: None,
        language: None,
        topics: Vec::new(),
        visibility: Visibility::Public,
        fork_of: None,
        default_branch: "main".to_owned(),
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

fn issue() -> Issue {
    Issue {
        id: ISSUE,
        node_id: node_id::entity(node_id::ISSUE, ISSUE),
        repo_id: REPO,
        number: 1,
        title: "an issue".to_owned(),
        body: Some("body".to_owned()),
        user_id: OWNER,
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

fn bench(c: &mut Criterion) {
    let store = StoreBuilder::new().build();
    store
        .update(|tx| {
            tx.table_mut::<Accounts>().insert(account(OWNER, "alice"))?;
            tx.table_mut::<Repos>().insert(repo())?;
            tx.table_mut::<Issues>().insert(issue())?;
            for n in 0..COMMENTS {
                let id = 100 + n;
                tx.table_mut::<IssueComments>().insert(IssueComment {
                    id,
                    node_id: node_id::entity(node_id::ISSUE_COMMENT, id),
                    repo_id: REPO,
                    issue_id: ISSUE,
                    user_id: OWNER,
                    body: format!("comment {n}"),
                    via_app_id: None,
                    created_at: Timestamp::SEED,
                    updated_at: Timestamp::SEED,
                    last_edited_at: None,
                })?;
            }
            Ok(())
        })
        .unwrap();
    let urls = Urls::new(&Config::default(), "");

    c.bench_function("issues_render_a_page_of_30_comments", |b| {
        b.iter(|| {
            store
                .view(|tx| {
                    let repo = tx.table::<Repos>().get(REPO).unwrap();
                    let issue = tx.table::<Issues>().get(ISSUE).unwrap();
                    let page: Vec<_> = tx
                        .table::<IssueComments>()
                        .children(ISSUE)
                        .map(|c| comment_view(tx, &urls, repo, "alice/public", issue, c))
                        .collect();
                    Ok(serde_json::to_vec(black_box(&page)).unwrap())
                })
                .unwrap()
        });
    });
    c.bench_function("issues_render_one_issue", |b| {
        b.iter(|| {
            store
                .view(|tx| {
                    let repo = tx.table::<Repos>().get(REPO).unwrap();
                    let issue = tx.table::<Issues>().get(ISSUE).unwrap();
                    let v = issue_view(tx, &urls, repo, "alice/public", issue);
                    Ok(serde_json::to_vec(black_box(&v)).unwrap())
                })
                .unwrap()
        });
    });
}

fn personal(user: Arc<Account>) -> Actor {
    Actor::User {
        user,
        token: Arc::new(Token {
            id: 4,
            token: String::new(),
            kind: TokenKind::Personal,
            app_id: None,
            installation_id: None,
            user_id: Some(OWNER),
            repo_ids: None,
            permissions: BTreeMap::new(),
            scopes: vec!["repo".into()],
            expires_at: None,
            revoked: false,
            owner_seeded: false,
            created_at: Timestamp::SEED,
        }),
    }
}

fn seed_pull(store: &Store, git: &Git) -> (Arc<Repo>, Arc<Account>) {
    store
        .update_quiet(|tx| {
            let account = tx.table_mut::<Accounts>().insert(account(OWNER, "alice"))?;
            let repo = tx.table_mut::<Repos>().insert(repo())?;
            let sig = Signature::seed();
            let base = git.commit(
                tx,
                REPO,
                OWNER,
                "main",
                None,
                &[],
                "root",
                &sig,
                &sig,
                false,
            )?;
            git.update_ref(
                tx,
                REPO,
                OWNER,
                "refs/heads/feature",
                None,
                Some(base),
                false,
            )?;
            let change = FileChange::Write {
                path: "feature.txt".into(),
                mode: EntryMode::File,
                data: b"content\n".to_vec().into(),
            };
            git.commit(
                tx,
                REPO,
                OWNER,
                "feature",
                Some(base),
                &[change],
                "feature",
                &sig,
                &sig,
                false,
            )?;
            Ok((repo, account))
        })
        .unwrap()
}

fn pull_label_edit(c: &mut Criterion) {
    let mut builder = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut builder);
    let mut rest = Registry::new();
    let mut gql = hubdouble_gql::Registry::new();
    let mut admin = Admin::new();
    let mut registrar = Registrar {
        store: &mut builder,
        git: &mut git,
        rest: &mut rest,
        gql: &mut gql,
        admin: &mut admin,
    };
    hubdouble_api_pulls::register(&mut registrar);
    hubdouble_api_issues::register(&mut registrar);
    let git = git.build();
    let store = builder.build();
    let clock = ManualClock::new(Timestamp::SEED);
    let (repo, account) = seed_pull(&store, &git);
    let actor = personal(account);
    let headers = HeaderMap::new();
    let query = Query::default();
    let urls = Urls::new(&Config::default(), "");
    let call = |method: Method, path: &str, body: &Bytes| {
        let route = rest.route(&method, path).unwrap();
        let handler = route.entry.unwrap().handler;
        store
            .update_quiet(|tx| {
                handler(&mut Ctx::new(Parts {
                    operation_id: route.operation_id,
                    path,
                    params: &route.params,
                    query: &query,
                    headers: &headers,
                    body,
                    actor: &actor,
                    repo: Some(&repo),
                    git: &git,
                    read_jobs: &ReadJobs::default(),
                    access: Access::Write(tx.reborrow()),
                    clock: &clock,
                    urls: &urls,
                }))
            })
            .unwrap()
    };
    let open = Bytes::from(r#"{"title":"feature","head":"feature","base":"main"}"#);
    call(Method::POST, "/repos/alice/public/pulls", &open);
    let edits = [
        Bytes::from(r#"{"labels":["a","b","c","d"]}"#),
        Bytes::from(r#"{"labels":[]}"#),
    ];
    let mut next = edits.iter().cycle();
    c.bench_function("issues_edit_4_labels_of_a_pull_request", |b| {
        b.iter(|| {
            let body = next.next().unwrap();
            black_box(call(Method::PATCH, "/repos/alice/public/issues/1", body))
        });
    });
}

criterion_group!(benches, bench, pull_label_edit);
criterion_main!(benches);
