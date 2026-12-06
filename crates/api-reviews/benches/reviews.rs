#![expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]

use std::{
    collections::BTreeMap,
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};

use criterion::{Criterion, criterion_group, criterion_main};
use http::{HeaderMap, Method};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_api_reviews::Baselines;
use hubdouble_auth::Actor;
use hubdouble_git::{
    Commit, EntryMode, FileChange, Git, GitBuilder, ObjectData, ObjectId, ReadJobs, Signature,
};
use hubdouble_model::{
    Account, AccountKind, ApiError, Enforcement, Issue, IssueState, ManualClock, Pull, PullRef,
    Repo, Review, ReviewComment, ReviewState, Rule, Ruleset, RulesetSource, RulesetTarget, Side,
    SubjectType, Timestamp, Token, TokenKind, Visibility, node_id,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query, Registry};
use hubdouble_store::{
    Accounts, Issues, Repos, ReviewComments, ReviewThreads, Reviews, Rulesets, Store, StoreBuilder,
    TxMut,
};
use serde_json::json;

const NOW: Timestamp = Timestamp::SEED;
const FILE_LINES: usize = 3000;
const THREADS: usize = 1000;
const INSERTED_LINES: usize = 20_000;
const PULL_HEAD: &str = "refs/pull/1/head";

fn owner_and_repo(tx: &mut TxMut<'_>) -> Result<(Arc<Account>, Arc<Repo>), ApiError> {
    let account = tx.table_mut::<Accounts>().insert(Account {
        id: 1,
        node_id: node_id::entity(node_id::USER, 1),
        login: "owner".to_owned(),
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
        created_at: NOW,
        updated_at: NOW,
    })?;
    let repo = tx.table_mut::<Repos>().insert(Repo {
        id: 2,
        node_id: node_id::entity(node_id::REPOSITORY, 2),
        owner_id: 1,
        name: "repo".to_owned(),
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
        squash_merge_commit_title: hubdouble_model::SquashMergeCommitTitle::CommitOrPrTitle,
        squash_merge_commit_message: hubdouble_model::SquashMergeCommitMessage::CommitMessages,
        allow_auto_merge: false,
        delete_branch_on_merge: false,
        collaborators: Vec::new(),
        created_at: NOW,
        updated_at: NOW,
        pushed_at: None,
    })?;
    Ok((account, repo))
}

fn populate(tx: &mut TxMut<'_>) -> Result<(), ApiError> {
    owner_and_repo(tx)?;
    let base = PullRef {
        repo_id: Some(2),
        ref_name: "main".to_owned(),
        sha: "1".repeat(40),
    };
    let head = PullRef {
        ref_name: "topic".to_owned(),
        ..base.clone()
    };
    tx.table_mut::<Issues>().insert(pull_issue(base, head))?;
    for id in 5..1005 {
        tx.table_mut::<Reviews>().insert(Review {
            id,
            node_id: node_id::entity(node_id::REVIEW, id),
            repo_id: 2,
            issue_id: 3,
            user_id: 1,
            body: "Please check this change".to_owned(),
            state: ReviewState::Commented,
            commit_id: Some("1".repeat(40)),
            submitted_at: Some(NOW),
            created_at: NOW,
            last_edited_at: None,
        })?;
    }
    Ok(())
}

fn pull_issue(base: PullRef, head: PullRef) -> Issue {
    Issue {
        id: 3,
        node_id: node_id::entity(node_id::ISSUE, 3),
        repo_id: 2,
        number: 1,
        title: "Review the change".to_owned(),
        body: None,
        user_id: 1,
        state: IssueState::Open,
        state_reason: None,
        locked: false,
        active_lock_reason: None,
        label_ids: vec![],
        assignee_ids: vec![],
        closed_by: None,
        created_at: NOW,
        updated_at: NOW,
        closed_at: None,
        last_edited_at: None,
        pull: Some(Pull {
            id: 4,
            node_id: node_id::entity(node_id::PULL_REQUEST, 4),
            head,
            base,
            draft: false,
            merged_at: None,
            merge_commit_sha: None,
            merged_by: None,
            mergeable: None,
            rebaseable: None,
            maintainer_can_modify: true,
            requested_reviewers: vec![],
            requested_teams: vec![],
        }),
    }
}

fn world() -> (Store, Git, Registry) {
    let mut store = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut store);
    hubdouble_api_pulls::register_tables(&mut store);
    let mut rest = Registry::new();
    hubdouble_api_reviews::register(&mut Registrar {
        store: &mut store,
        rest: &mut rest,
        gql: &mut hubdouble_gql::Registry::new(),
        git: &mut git,
        admin: &mut Admin::new(),
    });
    let store = store.build();
    let git = git.build();
    (store, git, rest)
}

fn write(path: &str, text: String) -> FileChange {
    FileChange::Write {
        path: path.to_owned(),
        data: text.into_bytes().into(),
        mode: EntryMode::File,
    }
}

fn source(edited: bool) -> String {
    (0..FILE_LINES)
        .map(|i| {
            if edited && i % 3 == 0 {
                format!("line {i} edited\n")
            } else {
                format!("line {i}\n")
            }
        })
        .collect()
}

fn history(tx: &mut TxMut<'_>, git: &Git) -> Result<(ObjectId, [ObjectId; 2]), ApiError> {
    let sig = Signature::seed();
    let lib = [write("src/lib.rs", source(false))];
    let root = git.commit(tx, 2, 1, "main", None, &lib, "root", &sig, &sig, false)?;
    let mut tips = [root; 2];
    for (tip, branch) in tips.iter_mut().zip(["base-a", "base-b"]) {
        git.update_ref(
            tx,
            2,
            1,
            &format!("refs/heads/{branch}"),
            None,
            Some(root),
            false,
        )?;
        let notes = [write(&format!("docs/{branch}.md"), "notes\n".to_owned())];
        *tip = git.commit(
            tx,
            2,
            1,
            branch,
            Some(root),
            &notes,
            branch,
            &sig,
            &sig,
            false,
        )?;
    }
    git.update_ref(tx, 2, 1, "refs/heads/feature", None, Some(root), false)?;
    let edit = [write("src/lib.rs", source(true))];
    let head = git.commit(
        tx,
        2,
        1,
        "feature",
        Some(root),
        &edit,
        "edit",
        &sig,
        &sig,
        false,
    )?;
    git.update_ref(
        tx,
        2,
        1,
        "refs/heads/main",
        Some(root),
        Some(tips[0]),
        false,
    )?;
    Ok((head, tips))
}

fn owner(user: Arc<Account>) -> Actor {
    Actor::User {
        user,
        token: Arc::new(Token {
            id: 9,
            token: String::new(),
            kind: TokenKind::Personal,
            app_id: None,
            installation_id: None,
            user_id: Some(1),
            repo_ids: None,
            permissions: BTreeMap::new(),
            scopes: vec!["repo".into()],
            expires_at: None,
            revoked: false,
            owner_seeded: false,
            created_at: NOW,
        }),
    }
}

fn threaded_pull(store: &Store, git: &Git, rest: &Registry) -> (ObjectId, [ObjectId; 2]) {
    let path = "/repos/owner/repo/pulls/1/comments";
    let route = rest.route(&Method::POST, path).unwrap();
    let create = route.entry.unwrap().handler;
    let clock = ManualClock::new(NOW);
    let query = Query::default();
    let headers = HeaderMap::new();
    store
        .update_quiet(|tx| {
            let (account, repo) = owner_and_repo(tx)?;
            let (head, tips) = history(tx, git)?;
            let base = PullRef {
                repo_id: Some(2),
                ref_name: "main".to_owned(),
                sha: tips[0].to_string(),
            };
            let topic = PullRef {
                ref_name: "feature".to_owned(),
                sha: head.to_string(),
                ..base.clone()
            };
            tx.table_mut::<Issues>().insert(pull_issue(base, topic))?;
            let actor = owner(account);
            let urls = Urls::new(tx.config(), "");
            for n in 0..THREADS {
                let body = format!(
                    r#"{{"body":"Check this","commit_id":"{head}","path":"src/lib.rs","line":{},"side":"RIGHT"}}"#,
                    n * 3 + 1
                )
                .into();
                create(&mut Ctx::new(Parts {
                    operation_id: route.operation_id,
                    path,
                    params: &route.params,
                    query: &query,
                    headers: &headers,
                    body: &body,
                    actor: &actor,
                    repo: Some(&repo),
                    git,
                    read_jobs: &ReadJobs::default(),
                    access: Access::Write(tx.reborrow()),
                    clock: &clock,
                    urls: &urls,
                }))?;
            }
            Ok((head, tips))
        })
        .unwrap()
}

fn tree_of(store: &Store, git: &Git, commit: ObjectId) -> ObjectId {
    let object = store.view(|tx| Ok(git.object(tx, 2, commit)?)).unwrap();
    match object.data {
        ObjectData::Commit(commit) => commit.tree,
        _ => panic!("{commit} is not a commit"),
    }
}

fn bench(c: &mut Criterion) {
    let (store, git, rest) = world();
    store.update(populate).unwrap();
    let path = "/repos/owner/repo/pulls/1/reviews";
    let route = rest.route(&Method::GET, path).unwrap();
    let handler = route.entry.unwrap().handler;
    let clock = ManualClock::new(NOW);
    let query = Query::parse("per_page=100&page=2");
    let headers = HeaderMap::new();
    let body = "".into();
    c.bench_function("list_100_reviews_from_1000", |b| {
        b.iter(|| {
            let reply = store
                .view(|tx| {
                    handler(&mut Ctx::new(Parts {
                        operation_id: route.operation_id,
                        path,
                        params: &route.params,
                        query: &query,
                        headers: &headers,
                        body: &body,
                        actor: &Actor::Anonymous,
                        repo: tx.table::<Repos>().get(2),
                        git: &git,
                        read_jobs: &ReadJobs::default(),
                        access: Access::Read(tx),
                        clock: &clock,
                        urls: &Urls::new(tx.config(), ""),
                    }))
                })
                .unwrap();
            black_box(reply);
        });
    });

    let (store, git, rest) = world();
    let mut tips = threaded_pull(&store, &git, &rest).1;
    c.bench_function("push_to_the_base_of_a_pull_with_1000_review_threads", |b| {
        b.iter(|| {
            store
                .update_quiet(|tx| {
                    let main = "refs/heads/main";
                    Ok(git.update_ref(tx, 2, 1, main, Some(tips[0]), Some(tips[1]), true)?)
                })
                .unwrap();
            tips.swap(0, 1);
        });
    });
    head_push(c);
    forced_head_push(c);
    base_push(c);
    stale_base_push(c);
    review_comments(c);
}

fn comment_rows(tx: &mut TxMut<'_>) -> Result<(), ApiError> {
    populate(tx)?;
    for id in 2000..3000 {
        tx.table_mut::<ReviewComments>().insert(ReviewComment {
            id,
            node_id: node_id::entity(node_id::REVIEW_COMMENT, id),
            repo_id: 2,
            issue_id: 3,
            user_id: 1,
            review_id: Some(if id % 2 == 0 { 5 } else { 6 }),
            thread_id: id,
            in_reply_to_id: None,
            body: "Please check this line".to_owned(),
            path: "src/lib.rs".to_owned(),
            diff_hunk: "@@ -1,1 +1,1 @@\n-a\n+b".to_owned(),
            commit_id: "1".repeat(40),
            original_commit_id: "1".repeat(40),
            line: Some(1),
            original_line: Some(1),
            start_line: None,
            original_start_line: None,
            side: Some(Side::Right),
            start_side: None,
            position: Some(2),
            original_position: Some(2),
            subject_type: SubjectType::Line,
            via_app_id: None,
            created_at: NOW,
            updated_at: NOW,
            last_edited_at: None,
        })?;
    }
    Ok(())
}

fn review_comments(c: &mut Criterion) {
    let (store, git, rest) = world();
    store.update(comment_rows).unwrap();
    let path = "/repos/owner/repo/pulls/1/reviews/5/comments";
    let route = rest.route(&Method::GET, path).unwrap();
    let handler = route.entry.unwrap().handler;
    let clock = ManualClock::new(NOW);
    let query = Query::parse("per_page=100&page=2");
    let headers = HeaderMap::new();
    let body = "".into();
    c.bench_function("list_100_comments_of_a_review_from_1000", |b| {
        b.iter(|| {
            let reply = store
                .view(|tx| {
                    handler(&mut Ctx::new(Parts {
                        operation_id: route.operation_id,
                        path,
                        params: &route.params,
                        query: &query,
                        headers: &headers,
                        body: &body,
                        actor: &Actor::Anonymous,
                        repo: tx.table::<Repos>().get(2),
                        git: &git,
                        read_jobs: &ReadJobs::default(),
                        access: Access::Read(tx),
                        clock: &clock,
                        urls: &Urls::new(tx.config(), ""),
                    }))
                })
                .unwrap();
            black_box(reply);
        });
    });
}

fn head_push(c: &mut Criterion) {
    let (store, git, rest) = world();
    let tip = threaded_pull(&store, &git, &rest).0;
    let sig = Signature::seed();
    let grown = store
        .update_quiet(|tx| {
            let text = format!("{}{}", "inserted\n".repeat(INSERTED_LINES), source(true));
            let lib = [write("src/lib.rs", text)];
            git.update_ref(tx, 2, 1, "refs/heads/grown", None, Some(tip), false)?;
            git.update_ref(tx, 2, 1, PULL_HEAD, None, Some(tip), false)?;
            Ok(git.commit(
                tx,
                2,
                1,
                "grown",
                Some(tip),
                &lib,
                "grow",
                &sig,
                &sig,
                false,
            )?)
        })
        .unwrap();
    push_steps(
        c,
        "push_an_insertion_above_1000_review_threads_to_the_head_of_a_pull",
        (&store, &git),
        (PULL_HEAD, false),
        (tip, tree_of(&store, &git, grown)),
        i64::try_from(INSERTED_LINES).unwrap(),
        (THREADS, 0),
    );
}

fn forced_head_push(c: &mut Criterion) {
    let (store, git, rest) = world();
    let tip = threaded_pull(&store, &git, &rest).0;
    let sig = Signature::seed();
    let grown = store
        .update_quiet(|tx| {
            let text = format!("{}{}", "inserted\n".repeat(INSERTED_LINES), source(true));
            let lib = [write("src/lib.rs", text)];
            git.update_ref(tx, 2, 1, "refs/heads/grown", None, Some(tip), false)?;
            git.update_ref(tx, 2, 1, PULL_HEAD, None, Some(tip), false)?;
            Ok(git.commit(
                tx,
                2,
                1,
                "grown",
                Some(tip),
                &lib,
                "grow",
                &sig,
                &sig,
                false,
            )?)
        })
        .unwrap();
    push_steps(
        c,
        "force_push_an_insertion_above_1000_review_threads_to_the_head_of_a_pull",
        (&store, &git),
        (PULL_HEAD, true),
        (tip, tree_of(&store, &git, grown)),
        i64::try_from(INSERTED_LINES).unwrap(),
        (THREADS, 0),
    );
}

fn base_push(c: &mut Criterion) {
    let (store, git, rest) = world();
    let (_, [noted, _]) = threaded_pull(&store, &git, &rest);
    let root = store
        .view(|tx| Ok(git.resolve_ref(tx, 2, "refs/heads/main")?))
        .unwrap();
    push_steps(
        c,
        "push_a_commit_that_keeps_the_merge_base_to_the_base_of_a_pull_with_1000_review_threads",
        (&store, &git),
        ("refs/heads/main", false),
        (root, tree_of(&store, &git, noted)),
        0,
        (THREADS, 0),
    );
}

type LiveState = (Vec<(i64, Option<i64>)>, Vec<(i64, ReviewState)>);

fn live_state(store: &Store) -> LiveState {
    store
        .view(|tx| {
            let threads = tx
                .table::<ReviewThreads>()
                .iter()
                .filter(|t| !t.is_outdated)
                .map(|t| (t.id, t.line))
                .collect();
            let reviews = tx
                .table::<Reviews>()
                .iter()
                .filter(|r| r.state != ReviewState::Dismissed)
                .map(|r| (r.id, r.state))
                .collect();
            Ok((threads, reviews))
        })
        .unwrap()
}

fn baselines_hold(store: &Store, pushed: ObjectId, pushed_base: bool) -> bool {
    store
        .view(|tx| {
            let baselines = tx.table::<Baselines>();
            Ok(tx
                .table::<Reviews>()
                .iter()
                .filter(|r| r.state == ReviewState::Approved)
                .all(|r| {
                    baselines
                        .get(r.id)
                        .is_some_and(|b| pushed == if pushed_base { b.state.0 } else { b.state.1 })
                }))
        })
        .unwrap()
}

fn push_steps(
    c: &mut Criterion,
    name: &str,
    (store, git): (&Store, &Git),
    (branch, forced): (&str, bool),
    (tip, tree): (ObjectId, ObjectId),
    shift: i64,
    (threads, approvals): (usize, usize),
) {
    let before_warm = tip;
    let sig = Signature::seed();
    let step = |tree: ObjectId, parent: ObjectId, message: String| Commit {
        tree,
        parents: vec![parent],
        author: sig.clone(),
        committer: sig.clone(),
        message,
        gpg_signature: None,
    };
    let state = || live_state(store);
    let held = |pushed| baselines_hold(store, pushed, branch.starts_with("refs/heads/"));
    let seed = state();
    assert_eq!(
        seed.0.len(),
        threads,
        "{name} seeds another count of live threads"
    );
    assert!(
        seed.0.iter().all(|(_, line)| line.is_some()),
        "{name} seeds a live thread without a line"
    );
    assert_eq!(
        seed.1
            .iter()
            .filter(|(_, state)| *state == ReviewState::Approved)
            .count(),
        approvals,
        "{name} seeds another count of approvals"
    );
    let warm = step(tree_of(store, git, tip), tip, "warm\n".to_owned());
    let tip = store
        .update_quiet(|tx| {
            let warm = git.write_commit(tx, 2, &warm)?;
            git.update_ref(tx, 2, 1, branch, Some(tip), Some(warm), false)?;
            Ok(warm)
        })
        .unwrap();
    assert_eq!(
        state(),
        seed,
        "{name} changed its threads or reviews before the timed pushes"
    );
    assert!(
        held(tip),
        "{name} kept an approval baseline from before its first push"
    );
    let seeded = store.snapshot();
    let moved = (
        seed.0
            .iter()
            .map(|&(id, line)| (id, line.map(|l| l + shift)))
            .collect::<Vec<_>>(),
        seed.1.clone(),
    );
    let parent = if forced { before_warm } else { tip };
    let mut n = 0;
    c.bench_function(name, |b| {
        b.iter_custom(|iters| {
            let mut spent = Duration::ZERO;
            for _ in 0..iters {
                n += 1;
                let next = store
                    .update_quiet(|tx| {
                        Ok(git.write_commit(tx, 2, &step(tree, parent, format!("step {n}\n")))?)
                    })
                    .unwrap();
                let started = Instant::now();
                store
                    .update_quiet(|tx| {
                        Ok(git.update_ref(tx, 2, 1, branch, Some(tip), Some(next), forced)?)
                    })
                    .unwrap();
                spent += started.elapsed();
                assert_eq!(
                    state(),
                    moved,
                    "{name} left its threads or reviews elsewhere"
                );
                assert!(
                    held(next),
                    "{name} left an approval baseline behind its push"
                );
                store.restore(&seeded);
            }
            spent
        });
    });
}

fn stale_base_push(c: &mut Criterion) {
    const PULLS: i64 = 100;
    let (store, git, _) = world();
    let sig = Signature::seed();
    let step = |tree: ObjectId, parent: ObjectId, message: String| Commit {
        tree,
        parents: vec![parent],
        author: sig.clone(),
        committer: sig.clone(),
        message,
        gpg_signature: None,
    };
    let (tree, tip) = store
        .update_quiet(|tx| {
            owner_and_repo(tx)?;
            let (head, tips) = history(tx, &git)?;
            let ObjectData::Commit(top) = git.object(tx, 2, tips[0])?.data else {
                panic!("{} is not a commit", tips[0]);
            };
            let mut tip = tips[0];
            for n in 0..5000 {
                tip = git.write_commit(tx, 2, &step(top.tree, tip, format!("step {n}\n")))?;
            }
            git.update_ref(tx, 2, 1, "refs/heads/main", Some(tips[0]), Some(tip), false)?;
            tx.table_mut::<Rulesets>().insert(stale_review_rule())?;
            for n in 0..PULLS {
                let base = PullRef {
                    repo_id: Some(2),
                    ref_name: "main".to_owned(),
                    sha: tip.to_string(),
                };
                let topic = PullRef {
                    ref_name: "feature".to_owned(),
                    sha: head.to_string(),
                    ..base.clone()
                };
                let mut issue = pull_issue(base, topic);
                issue.id = 100 + n;
                issue.number = 1 + n;
                issue.node_id = node_id::entity(node_id::ISSUE, issue.id);
                if let Some(pull) = &mut issue.pull {
                    pull.id = 1000 + n;
                    pull.node_id = node_id::entity(node_id::PULL_REQUEST, pull.id);
                }
                tx.table_mut::<Issues>().insert(issue)?;
                tx.table_mut::<Reviews>().insert(Review {
                    id: 5000 + n,
                    node_id: node_id::entity(node_id::REVIEW, 5000 + n),
                    repo_id: 2,
                    issue_id: 100 + n,
                    user_id: 1,
                    body: String::new(),
                    state: ReviewState::Approved,
                    commit_id: Some(head.to_string()),
                    submitted_at: Some(NOW),
                    created_at: NOW,
                    last_edited_at: None,
                })?;
            }
            Ok((top.tree, tip))
        })
        .unwrap();
    push_steps(
        c,
        "push_a_commit_that_keeps_the_merge_base_to_the_base_of_100_approved_pulls_under_a_stale_review_rule",
        (&store, &git),
        ("refs/heads/main", false),
        (tip, tree),
        0,
        (0, usize::try_from(PULLS).unwrap()),
    );
}

fn stale_review_rule() -> Ruleset {
    Ruleset {
        id: 7,
        node_id: node_id::entity(node_id::RULESET, 7),
        source_type: RulesetSource::Repository,
        source_id: 2,
        repo_id: Some(2),
        name: "reviews".to_owned(),
        target: RulesetTarget::Branch,
        enforcement: Enforcement::Active,
        bypass_actors: Vec::new(),
        conditions: Some(json!({"ref_name": {"include": ["~ALL"], "exclude": []}})),
        rules: vec![Rule {
            rule_type: "pull_request".to_owned(),
            parameters: Some(json!({"dismiss_stale_reviews_on_push": true,
                                    "require_code_owner_review": false,
                                    "require_last_push_approval": false,
                                    "required_approving_review_count": 1,
                                    "required_review_thread_resolution": false})),
        }],
        created_at: NOW,
        updated_at: NOW,
    }
}

criterion_group!(benches, bench);
criterion_main!(benches);
