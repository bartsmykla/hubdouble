use std::collections::BTreeMap;
use std::hint::black_box;
use std::sync::Arc;

use bytes::Bytes;
use criterion::{Criterion, criterion_group, criterion_main};
use http::{HeaderMap, Method};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_api_issues::{
    Dependencies, Dependency, IssueMilestone, IssueMilestones, Milestone, Milestones, SubIssue,
    SubIssues, comment_view, issue_view,
};
use hubdouble_auth::Actor;
use hubdouble_git::{EntryMode, FileChange, Git, GitBuilder, ReadJobs, Signature};
use hubdouble_model::{
    Account, AccountKind, ApiError, Config, Issue, IssueComment, IssueState, ManualClock, Pull,
    PullRef, Reaction, ReactionContent, ReactionSubjectKind, Repo, Timestamp, Token, TokenKind,
    Visibility, node_id,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query, Registry, Reply};
use hubdouble_store::{
    Accounts, Deleted, IssueComments, Issues, Reactions, Repos, Store, StoreBuilder,
};

const OWNER: i64 = 1;
const REPO: i64 = 2;
const ISSUE: i64 = 3;
const COMMENTS: i64 = 30;
const SMALL: i64 = 9;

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

#[expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]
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

#[expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]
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

#[expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]
fn seed_listed_repos(store: &Store, repo: &Repo) {
    store
        .update_quiet(|tx| {
            for r in 0..10 {
                let repo_id = 20_000 + r;
                tx.table_mut::<Repos>().insert(Repo {
                    id: repo_id,
                    node_id: node_id::entity(node_id::REPOSITORY, repo_id),
                    name: format!("listed-{r}"),
                    ..repo.clone()
                })?;
                for n in 1..=10 {
                    let id = repo_id * 100 + n;
                    tx.table_mut::<Issues>().insert(Issue {
                        id,
                        node_id: node_id::entity(node_id::ISSUE, id),
                        repo_id,
                        number: n,
                        ..issue()
                    })?;
                }
            }
            Ok(())
        })
        .unwrap();
}

#[expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]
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
    seed_listed_repos(&store, &repo);
    let everything = Query::parse("filter=all&per_page=100");
    let route = rest.route(&Method::GET, "/issues").unwrap();
    let handler = route.entry.unwrap().handler;
    let none = Bytes::new();
    c.bench_function("issues_list_100_across_repositories", |b| {
        b.iter(|| {
            store
                .view(|tx| {
                    black_box(handler(&mut Ctx::new(Parts {
                        operation_id: route.operation_id,
                        path: "/issues",
                        params: &route.params,
                        query: &everything,
                        headers: &headers,
                        body: &none,
                        actor: &actor,
                        repo: None,
                        git: &git,
                        read_jobs: &ReadJobs::default(),
                        access: Access::Read(tx),
                        clock: &clock,
                        urls: &urls,
                    })))
                })
                .unwrap()
        });
    });
}

#[expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]
fn closed_by_one_body(c: &mut Criterion) {
    const NAMED: i64 = 5_000;
    let mut builder = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut builder);
    let mut rest = Registry::new();
    let mut gql = hubdouble_gql::Registry::new();
    let mut registrar = Registrar {
        store: &mut builder,
        git: &mut git,
        rest: &mut rest,
        gql: &mut gql,
        admin: &mut Admin::new(),
    };
    hubdouble_api_pulls::register(&mut registrar);
    hubdouble_api_issues::register(&mut registrar);
    let git = git.build();
    let store = builder.build();
    let body = (1..=NAMED).fold(String::new(), |body, n| {
        body + "Closes #" + &n.to_string() + "\n"
    });
    let urls = store
        .update_quiet(|tx| {
            tx.table_mut::<Accounts>().insert(account(OWNER, "alice"))?;
            tx.table_mut::<Repos>().insert(repo())?;
            for number in 1..=NAMED {
                let id = 100 + number;
                tx.table_mut::<Issues>().insert(Issue {
                    id,
                    node_id: node_id::entity(node_id::ISSUE, id),
                    number,
                    ..issue()
                })?;
            }
            let id = 100 + NAMED + 1;
            let side = |ref_name: &str| PullRef {
                repo_id: Some(REPO),
                ref_name: ref_name.to_owned(),
                sha: "0".repeat(40),
            };
            tx.table_mut::<Issues>().insert(Issue {
                id,
                node_id: node_id::entity(node_id::PULL_REQUEST, id),
                number: NAMED + 1,
                body: Some(body.clone()),
                pull: Some(Pull {
                    id,
                    node_id: node_id::entity(node_id::PULL_REQUEST, id),
                    head: side("feature"),
                    base: side("main"),
                    draft: false,
                    merged_at: None,
                    merge_commit_sha: None,
                    merged_by: None,
                    mergeable: None,
                    rebaseable: None,
                    maintainer_can_modify: false,
                    requested_reviewers: Vec::new(),
                    requested_teams: Vec::new(),
                }),
                ..issue()
            })?;
            Ok(Urls::new(tx.config(), ""))
        })
        .unwrap();
    let ids: Vec<String> = (1..=100)
        .map(|number| node_id::entity(node_id::ISSUE, 100 + number))
        .collect();
    let variables = serde_json::json!({ "ids": ids });
    let variables =
        hubdouble_gql::Variables::from(variables.as_object().cloned().unwrap_or_default());
    let clock = ManualClock::new(Timestamp::SEED);
    let query = "query($ids: [ID!]!) { nodes(ids: $ids) { ... on Issue { \
                 closedByPullRequestsReferences(first: 1) { totalCount } } } }";
    let run = || {
        hubdouble_gql::execute(
            &gql,
            &store,
            &git,
            &Actor::Anonymous,
            hubdouble_gql::Request {
                query,
                operation_name: None,
                variables: &variables,
                clock: &clock,
                urls: &urls,
                request_id: "",
            },
        )
        .unwrap()
    };
    let answer = serde_json::to_value(run()).unwrap();
    let total = |node: usize| &answer["data"]["nodes"][node]["closedByPullRequestsReferences"];
    assert_eq!(total(0)["totalCount"], 1, "{answer}");
    assert_eq!(total(10)["totalCount"], 0, "{answer}");
    c.bench_function(
        "issues_graphql_closed_by_of_100_issues_that_one_pull_body_of_5000_closing_words_names",
        |b| b.iter(|| black_box(run())),
    );
}

#[expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]
fn repository_deletion_beside_closing_commits(c: &mut Criterion) {
    const COMMITS: usize = 10_000;
    let mut builder = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut builder);
    let mut rest = Registry::new();
    let mut gql = hubdouble_gql::Registry::new();
    let mut registrar = Registrar {
        store: &mut builder,
        git: &mut git,
        rest: &mut rest,
        gql: &mut gql,
        admin: &mut Admin::new(),
    };
    hubdouble_api_pulls::register(&mut registrar);
    hubdouble_api_issues::register(&mut registrar);
    let git = git.build();
    let store = builder.build();
    let small = store
        .update_quiet(|tx| {
            tx.table_mut::<Accounts>().insert(account(OWNER, "alice"))?;
            tx.table_mut::<Repos>().insert(repo())?;
            let small = tx.table_mut::<Repos>().insert(Repo {
                id: SMALL,
                node_id: node_id::entity(node_id::REPOSITORY, SMALL),
                name: "small".to_owned(),
                ..repo()
            })?;
            let sig = Signature::seed();
            let mut parent = None;
            for _ in 0..COMMITS {
                parent = Some(git.commit(
                    tx,
                    REPO,
                    OWNER,
                    "main",
                    parent,
                    &[],
                    "Fixes #1",
                    &sig,
                    &sig,
                    false,
                )?);
            }
            Ok(small)
        })
        .unwrap();
    c.bench_function(
        "issues_delete_a_repository_beside_10000_commits_of_another_that_close_an_issue",
        |b| {
            b.iter(|| {
                store
                    .update(|tx| {
                        tx.delete(&Deleted::Repo(black_box(small.clone())))?;
                        Err::<(), _>(ApiError::not_found())
                    })
                    .unwrap_err()
            });
        },
    );
}

#[expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]
fn milestone_issue(c: &mut Criterion) {
    const MILESTONE: i64 = 900;
    const ISSUES: i64 = 100;
    let mut builder = StoreBuilder::new();
    builder.register_table::<Milestones>();
    builder.register_table::<IssueMilestones>();
    let store = builder.build();
    store
        .update(|tx| {
            tx.table_mut::<Accounts>().insert(account(OWNER, "alice"))?;
            tx.table_mut::<Repos>().insert(repo())?;
            tx.table_mut::<Milestones>().insert(Milestone {
                id: MILESTONE,
                node_id: node_id::entity("MI", MILESTONE),
                repo_id: REPO,
                number: 1,
                title: "v1".to_owned(),
                description: None,
                creator_id: OWNER,
                open: true,
                created_at: Timestamp::SEED,
                updated_at: Timestamp::SEED,
                due_on: None,
                closed_at: None,
            })?;
            for n in 0..ISSUES {
                let id = 1000 + n;
                tx.table_mut::<Issues>().insert(Issue {
                    id,
                    node_id: node_id::entity(node_id::ISSUE, id),
                    number: n + 1,
                    ..issue()
                })?;
                tx.table_mut::<IssueMilestones>().insert(IssueMilestone {
                    issue_id: id,
                    repo_id: REPO,
                    milestone_id: MILESTONE,
                })?;
            }
            Ok(())
        })
        .unwrap();
    let urls = Urls::new(&Config::default(), "");
    c.bench_function("issues_render_one_issue_of_a_milestone_of_100", |b| {
        b.iter(|| {
            store
                .view(|tx| {
                    let repo = tx.table::<Repos>().get(REPO).unwrap();
                    let issue = tx.table::<Issues>().get(1000).unwrap();
                    let v = issue_view(tx, &urls, repo, "alice/public", issue);
                    Ok(serde_json::to_vec(black_box(&v)).unwrap())
                })
                .unwrap()
        });
    });
}

#[expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]
fn relationship_issue(c: &mut Criterion) {
    const PARENT: i64 = 1000;
    const ISSUES: i64 = 100;
    let mut builder = StoreBuilder::new();
    builder.register_table::<SubIssues>();
    builder.register_table::<Dependencies>();
    let store = builder.build();
    store
        .update(|tx| {
            tx.table_mut::<Accounts>().insert(account(OWNER, "alice"))?;
            tx.table_mut::<Repos>().insert(repo())?;
            for n in 0..=ISSUES {
                let id = PARENT + n;
                tx.table_mut::<Issues>().insert(Issue {
                    id,
                    node_id: node_id::entity(node_id::ISSUE, id),
                    number: n + 1,
                    ..issue()
                })?;
                if n == 0 {
                    continue;
                }
                tx.table_mut::<SubIssues>().insert(SubIssue {
                    sub_issue_id: id,
                    repo_id: REPO,
                    parent_id: PARENT,
                    parent_repo_id: REPO,
                    priority: n,
                })?;
                tx.table_mut::<Dependencies>().insert(Dependency {
                    id: 5000 + n,
                    blocked_id: PARENT,
                    repo_id: REPO,
                    blocking_id: id,
                    blocking_repo_id: REPO,
                })?;
            }
            Ok(())
        })
        .unwrap();
    let urls = Urls::new(&Config::default(), "");
    let render = |id: i64| {
        store
            .view(|tx| {
                let repo = tx.table::<Repos>().get(REPO).unwrap();
                let issue = tx.table::<Issues>().get(id).unwrap();
                let v = issue_view(tx, &urls, repo, "alice/public", issue);
                Ok(serde_json::to_vec(black_box(&v)).unwrap())
            })
            .unwrap()
    };
    c.bench_function(
        "issues_render_a_parent_of_100_sub_issues_blocked_by_100",
        |b| b.iter(|| render(PARENT)),
    );
    c.bench_function("issues_render_one_sub_issue_of_100", |b| {
        b.iter(|| render(PARENT + ISSUES / 2));
    });
}

#[expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]
fn seed_issue_reactions(store: &Store, users: i64) {
    store
        .update_quiet(|tx| {
            let subject = tx.table::<Issues>().by_number(REPO, 1).unwrap().id;
            for user in 0..users {
                let id = tx.next_id();
                tx.table_mut::<Reactions>().insert(Reaction {
                    id,
                    node_id: node_id::entity(node_id::REACTION, id),
                    repo_id: REPO,
                    subject_kind: ReactionSubjectKind::Issue,
                    subject_id: subject,
                    user_id: if user == 0 { OWNER } else { 100_000 + user },
                    content: ReactionContent::Heart,
                    created_at: Timestamp::SEED,
                })?;
            }
            Ok(())
        })
        .unwrap();
}

#[expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]
fn relationship_lists(
    c: &mut Criterion,
    issues: usize,
    query: &Query,
    read: &dyn Fn(&str, &Query) -> Reply,
    call: &dyn Fn(Method, &str, &Query, &Bytes) -> Reply,
) {
    let id_of = |n: usize| {
        let path = format!("/repos/alice/public/issues/{n}");
        let issue: serde_json::Value = serde_json::from_slice(&read(&path, query).body).unwrap();
        issue["id"].clone()
    };
    let blocker = id_of(2);
    for n in 2..=issues {
        let id = id_of(n);
        let sub = Bytes::from(format!(r#"{{"sub_issue_id":{id}}}"#));
        let related = Bytes::from(format!(r#"{{"issue_id":{id}}}"#));
        call(
            Method::POST,
            "/repos/alice/public/issues/1/sub_issues",
            query,
            &sub,
        );
        call(
            Method::POST,
            "/repos/alice/public/issues/1/relates_to",
            query,
            &related,
        );
        let (waiting, by) = if n <= issues / 2 {
            (1, related)
        } else {
            (n, Bytes::from(format!(r#"{{"issue_id":{blocker}}}"#)))
        };
        let path = format!("/repos/alice/public/issues/{waiting}/dependencies/blocked_by");
        call(Method::POST, &path, query, &by);
    }
    c.bench_function("issues_list_page_of_30_sub_issues_of_99", |b| {
        b.iter(|| black_box(read("/repos/alice/public/issues/1/sub_issues", query)));
    });
    c.bench_function("issues_list_page_of_30_related_issues_of_99", |b| {
        b.iter(|| black_box(read("/repos/alice/public/issues/1/relates_to", query)));
    });
    c.bench_function("issues_list_page_of_30_blockers_of_49", |b| {
        b.iter(|| {
            black_box(read(
                "/repos/alice/public/issues/1/dependencies/blocked_by",
                query,
            ))
        });
    });
    c.bench_function("issues_list_page_of_30_blocked_issues_of_51", |b| {
        b.iter(|| {
            black_box(read(
                "/repos/alice/public/issues/2/dependencies/blocking",
                query,
            ))
        });
    });
}

#[expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]
#[expect(
    clippy::too_many_lines,
    reason = "one setup of the whole issue routes serves every list benchmark"
)]
fn repository_events(c: &mut Criterion) {
    const ISSUES: usize = 100;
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
    let call = |method: Method, path: &str, query: &Query, body: &Bytes| {
        let route = rest.route(&method, path).unwrap();
        let handler = route.entry.unwrap().handler;
        store
            .update_quiet(|tx| {
                handler(&mut Ctx::new(Parts {
                    operation_id: route.operation_id,
                    path,
                    params: &route.params,
                    query,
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
    let open = Bytes::from(r#"{"title":"t"}"#);
    let edits = [
        Bytes::from(r#"{"labels":["a","b"]}"#),
        Bytes::from(r#"{"labels":[]}"#),
        Bytes::from(r#"{"state":"closed"}"#),
    ];
    for n in 1..=ISSUES {
        call(Method::POST, "/repos/alice/public/issues", &query, &open);
        for body in &edits {
            let path = format!("/repos/alice/public/issues/{n}");
            call(Method::PATCH, &path, &query, body);
        }
    }
    let none = Bytes::new();
    let read = |path: &str, query: &Query| {
        let route = rest.route(&Method::GET, path).unwrap();
        let handler = route.entry.unwrap().handler;
        store
            .view(|tx| {
                handler(&mut Ctx::new(Parts {
                    operation_id: route.operation_id,
                    path,
                    params: &route.params,
                    query,
                    headers: &headers,
                    body: &none,
                    actor: &actor,
                    repo: Some(&repo),
                    git: &git,
                    read_jobs: &ReadJobs::default(),
                    access: Access::Read(tx),
                    clock: &clock,
                    urls: &urls,
                }))
            })
            .unwrap()
    };
    let list = "/repos/alice/public/issues/events";
    let all = Query::parse("per_page=100");
    let first: serde_json::Value = serde_json::from_slice(&read(list, &all).body).unwrap();
    let one = format!("{list}/{}", first[ISSUES / 2]["id"]);
    c.bench_function("issues_list_page_of_30_repository_events_of_500", |b| {
        b.iter(|| black_box(read(list, &query)));
    });
    c.bench_function("issues_read_one_event_of_500_repository_events", |b| {
        b.iter(|| black_box(read(&one, &query)));
    });
    seed_issue_reactions(&store, 500);
    c.bench_function(
        "issues_list_page_of_30_reactions_of_an_issue_with_500",
        |b| {
            b.iter(|| black_box(read("/repos/alice/public/issues/1/reactions", &query)));
        },
    );
    relationship_lists(c, ISSUES, &query, &read, &call);
    pull_state_events(c, &query, &read, &call);
}

#[expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]
fn pull_state_events(
    c: &mut Criterion,
    query: &Query,
    read: &dyn Fn(&str, &Query) -> Reply,
    call: &dyn Fn(Method, &str, &Query, &Bytes) -> Reply,
) {
    const CHANGES: usize = 200;
    let open = Bytes::from(r#"{"title":"t","head":"feature","base":"main"}"#);
    let created = call(Method::POST, "/repos/alice/public/pulls", query, &open);
    let pull: serde_json::Value = serde_json::from_slice(&created.body).unwrap();
    let path = format!("/repos/alice/public/pulls/{}", pull["number"]);
    for _ in 0..CHANGES {
        for state in ["closed", "open"] {
            let body = Bytes::from(format!(r#"{{"state":"{state}"}}"#));
            call(Method::PATCH, &path, query, &body);
        }
    }
    let events = format!("/repos/alice/public/issues/{}/events", pull["number"]);
    let listed: serde_json::Value = serde_json::from_slice(&read(&events, query).body).unwrap();
    assert_eq!(listed.as_array().map(Vec::len), Some(30));
    c.bench_function(
        "issues_list_page_of_30_events_of_a_pull_request_with_400_state_changes",
        |b| b.iter(|| black_box(read(&events, query))),
    );
    c.bench_function(
        "issues_list_page_of_30_repository_events_beside_400_pull_request_state_changes",
        |b| b.iter(|| black_box(read("/repos/alice/public/issues/events", query))),
    );
}

criterion_group!(
    benches,
    bench,
    pull_label_edit,
    closed_by_one_body,
    repository_deletion_beside_closing_commits,
    milestone_issue,
    relationship_issue,
    repository_events
);
criterion_main!(benches);
