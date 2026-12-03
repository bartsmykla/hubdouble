use std::{
    collections::BTreeMap,
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};

use criterion::{Criterion, criterion_group, criterion_main};
use http::{HeaderMap, Method};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_auth::Actor;
use hubdouble_git::{
    Commit, EntryMode, FileChange, Git, GitBuilder, ObjectData, ObjectId, ReadJobs, Signature,
};
use hubdouble_model::{
    Account, AccountKind, Enforcement, Issue, IssueState, ManualClock, Pull, PullRef, Repo, Review,
    ReviewState, Rule, Ruleset, RulesetSource, RulesetTarget, Timestamp, Visibility, node_id,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query, Registry};
use hubdouble_store::{Accounts, Issues, Repos, Reviews, Rulesets, Store, StoreBuilder};
use serde_json::json;

fn account() -> Account {
    Account {
        id: 1,
        node_id: node_id::entity(node_id::USER, 1),
        login: "acme".into(),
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
        id: 2,
        node_id: node_id::entity(node_id::REPOSITORY, 2),
        owner_id: 1,
        name: "repo".into(),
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
        allow_squash_merge: false,
        allow_rebase_merge: false,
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

fn seed_git(store: &Store, git: &Git) -> (Arc<Repo>, Arc<Account>, Urls) {
    store
        .update_quiet(|tx| {
            let account = tx.table_mut::<Accounts>().insert(account())?;
            let repo = tx.table_mut::<Repos>().insert(repo())?;
            let sig = Signature::seed();
            let base = git.commit(tx, repo.id, 1, "main", None, &[], "root", &sig, &sig, false)?;
            git.update_ref(
                tx,
                repo.id,
                1,
                "refs/heads/feature",
                None,
                Some(base),
                false,
            )?;
            git.commit(
                tx,
                repo.id,
                1,
                "feature",
                Some(base),
                &[FileChange::Write {
                    path: "feature.txt".into(),
                    mode: hubdouble_git::EntryMode::File,
                    data: b"content\n".to_vec().into(),
                }],
                "feature",
                &sig,
                &sig,
                false,
            )?;
            Ok((repo, account, Urls::new(tx.config(), "")))
        })
        .unwrap_or_else(|e| panic!("seed benchmark history: {e:?}"))
}

fn personal(user: Arc<Account>) -> Actor {
    Actor::User {
        user,
        token: Arc::new(hubdouble_model::Token {
            id: 3,
            token: String::new(),
            kind: hubdouble_model::TokenKind::Personal,
            app_id: None,
            installation_id: None,
            user_id: Some(1),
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

fn world() -> (Store, Git, Registry) {
    let mut builder = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut builder);
    let mut rest = Registry::new();
    hubdouble_api_pulls::register(&mut Registrar {
        store: &mut builder,
        git: &mut git,
        rest: &mut rest,
        gql: &mut hubdouble_gql::Registry::new(),
        admin: &mut Admin::new(),
    });
    (builder.build(), git.build(), rest)
}

fn bench(c: &mut Criterion) {
    let (store, git, rest) = world();
    let clock = ManualClock::new(Timestamp::SEED);
    let (repo, account, urls) = seed_git(&store, &git);
    let actor = personal(account);
    let headers = HeaderMap::new();
    let body = "".into();
    let query = Query::default();
    let path = "/repos/acme/repo/pulls";
    let route = rest
        .route(&Method::POST, path)
        .unwrap_or_else(|| panic!("POST {path} is absent"));
    let create = route
        .entry
        .unwrap_or_else(|| panic!("POST {path} has no handler"))
        .handler;
    let input = r#"{"title":"feature","head":"feature","base":"main"}"#.into();
    store
        .update_quiet(|tx| {
            let read_jobs = ReadJobs::default();
            let mut ctx = Ctx::new(Parts {
                operation_id: route.operation_id,
                path,
                params: &route.params,
                query: &query,
                headers: &headers,
                body: &input,
                actor: &actor,
                repo: Some(&repo),
                git: &git,
                read_jobs: &read_jobs,
                access: Access::Write(tx.reborrow()),
                clock: &clock,
                urls: &urls,
            });
            create(&mut ctx)?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("open benchmark pull request: {e:?}"));
    for path in [
        path,
        "/repos/acme/repo/pulls/1",
        "/repos/acme/repo/pulls/1/commits",
        "/repos/acme/repo/pulls/1/files",
        "/repos/acme/repo/commits/feature/pulls",
    ] {
        let route = rest
            .route(&Method::GET, path)
            .unwrap_or_else(|| panic!("GET {path} is absent"));
        let handler = route
            .entry
            .unwrap_or_else(|| panic!("GET {path} has no handler"))
            .handler;
        c.bench_function(route.operation_id, |b| {
            b.iter(|| {
                store
                    .view(|tx| {
                        let read_jobs = ReadJobs::default();
                        let mut ctx = Ctx::new(Parts {
                            operation_id: route.operation_id,
                            path,
                            params: &route.params,
                            query: &query,
                            headers: &headers,
                            body: &body,
                            actor: &Actor::Anonymous,
                            repo: Some(&repo),
                            git: &git,
                            read_jobs: &read_jobs,
                            access: Access::Read(tx),
                            clock: &clock,
                            urls: &urls,
                        });
                        handler(black_box(&mut ctx))
                    })
                    .unwrap_or_else(|e| panic!("GET {path}: {e:?}"))
            });
        });
    }
    codeowners_base_push(
        c,
        "push_a_commit_that_keeps_the_merge_base_to_the_base_of_100_pulls_with_codeowners",
        0,
        "* @owner\n",
    );
    codeowners_base_push(
        c,
        "push_a_commit_that_keeps_the_merge_base_to_the_base_of_100_pulls_with_codeowners_after_a_merge_of_65_root_commits",
        64,
        "* @owner\n",
    );
    codeowners_base_push(
        c,
        "push_a_commit_that_keeps_the_merge_base_to_the_base_of_100_pulls_with_20000_codeowners_rules_that_cover_each_file",
        0,
        &"* @owner\n".repeat(20_000),
    );
    codeowners_changes(c);
    codeowners_reads(c);
    one_more_pull(c);
    merge_base_change_beside_reviews(c);
}

fn merge_base_change_beside_reviews(c: &mut Criterion) {
    let (store, git, _) = world();
    seed_git(&store, &git);
    let issue = store
        .update_quiet(|tx| {
            let main = git.resolve_ref(tx, 2, "refs/heads/main")?;
            open_pull(tx, 1, (main, main));
            for _ in 0..100_000 {
                let review = tx.next_id();
                hubdouble_api_pulls::review_submitted(tx, review)?;
            }
            Ok(tx.table::<Issues>().by_number(2, 1).cloned())
        })
        .unwrap_or_else(|e| panic!("seed the reviews: {e:?}"))
        .unwrap_or_else(|| panic!("no pull request 1"));
    c.bench_function(
        "record_a_merge_base_change_beside_100000_submitted_reviews",
        |b| {
            b.iter(|| {
                store
                    .update_quiet(|tx| {
                        hubdouble_api_pulls::merge_base_changed(tx, black_box(&issue))
                    })
                    .unwrap_or_else(|e| panic!("record the merge base change: {e:?}"));
            });
        },
    );
}

fn shared_rules_and_own_rules(shared: u32, files: usize) -> (String, Vec<String>) {
    let width = shared.ilog2();
    let prefix = "x".repeat(width as usize);
    let paths: Vec<String> = (1..=files).map(|n| format!("{prefix}{n}.txt")).collect();
    let masks = (0..shared).fold(String::new(), |text, bits| {
        let mask: String = (0..width)
            .map(|bit| if bits >> bit & 1 == 1 { '?' } else { 'x' })
            .collect();
        text + &format!("{mask}* @shared-{bits}\n")
    });
    let owners = paths.iter().enumerate().fold(masks, |text, (n, path)| {
        text + &format!("/{path} @own-{n}\n")
    });
    (owners, paths)
}

fn sibling_directories_under_globs(globs: usize, files: usize) -> (String, Vec<String>) {
    let shared = (0..globs).fold(String::new(), |text, g| {
        let glob = format!("{}*{}", "a".repeat(g / 8 + 1), "a".repeat(g % 8 + 1));
        (0..63).fold(text, |text, n| text + &format!("/{glob}/q{g}x{n} @w{n}\n"))
    });
    let prefix = "a".repeat(globs / 8 + 1);
    let paths: Vec<String> = (0..files)
        .map(|m| format!("{prefix}x{m}aaaaaaaa/own"))
        .collect();
    let owners = paths.iter().enumerate().fold(shared, |text, (m, path)| {
        text + &format!("/{path} @own-{m}\n")
    });
    (owners, paths)
}

fn codeowners_reads(c: &mut Criterion) {
    let areas: String = (1..=1000).fold("* @acme\n".to_owned(), |text, n| {
        text + &format!("**/area-{n}/ @acme\n")
    });
    let files: Vec<String> = (1..=50)
        .map(|n| format!("src/area-{}/file.txt", n * 20))
        .collect();
    codeowners_read(
        c,
        "read_the_review_decision_of_an_approved_pull_of_50_files_with_1000_rules_that_start_with_a_wildcard",
        &areas,
        &files,
    );
    let past = format!("{areas}/{}x @acme\n", "a**/".repeat(100_000));
    codeowners_read(
        c,
        "read_the_review_decision_of_an_approved_pull_of_50_files_beside_1000_wildcard_rules_and_a_rule_that_repeats_a_double_star_slash_100000_times",
        &past,
        &files,
    );
    let (owners, files) = shared_rules_and_own_rules(1024, 2000);
    codeowners_read(
        c,
        "read_the_review_decision_of_an_approved_pull_of_2000_files_under_1024_shared_rules_of_unknown_owners_and_a_rule_each",
        &owners,
        &files,
    );
    let (owners, files) = sibling_directories_under_globs(512, 2000);
    codeowners_read(
        c,
        "read_the_review_decision_of_an_approved_pull_of_2000_sibling_directories_that_512_globs_of_63_rules_each_match",
        &owners,
        &files,
    );
}

fn codeowners_read(c: &mut Criterion, name: &str, owners: &str, paths: &[String]) {
    let (store, git, _) = world();
    seed_git(&store, &git);
    let tip = seed_codeowners(&store, &git, owners, paths, 1);
    let sig = Signature::seed();
    store
        .update_quiet(|tx| {
            tx.table_mut::<Rulesets>().insert(code_owner_rule())?;
            let next = git.commit(
                tx,
                2,
                1,
                "owners",
                Some(tip),
                &[owners_file(owners, 1)],
                "owners",
                &sig,
                &sig,
                false,
            )?;
            Ok(git.update_ref(tx, 2, 1, "refs/heads/main", Some(tip), Some(next), false)?)
        })
        .unwrap_or_else(|e| panic!("push the owners: {e:?}"));
    let issue = store
        .update_quiet(|tx| {
            let Some(opened) = tx
                .table::<Issues>()
                .iter()
                .find(|issue| issue.number == 1)
                .cloned()
            else {
                panic!("no pull 1");
            };
            let issue = Issue {
                user_id: 3,
                ..(*opened).clone()
            };
            tx.table_mut::<Issues>().replace(issue.clone())?;
            let id = tx.next_id();
            tx.table_mut::<Reviews>().insert(Review {
                id,
                node_id: node_id::entity(node_id::REVIEW, id),
                repo_id: 2,
                issue_id: issue.id,
                user_id: 1,
                body: String::new(),
                state: ReviewState::Approved,
                commit_id: issue.pull.as_ref().map(|p| p.head.sha.clone()),
                submitted_at: Some(Timestamp::SEED),
                created_at: Timestamp::SEED,
                last_edited_at: None,
            })?;
            Ok(issue)
        })
        .unwrap_or_else(|e| panic!("approve the pull: {e:?}"));
    let Some(pull) = issue.pull.as_ref() else {
        panic!("issue 1 is not a pull request");
    };
    let decision = store
        .view(|tx| Ok(hubdouble_api_pulls::review_decision(tx, &issue, pull)))
        .unwrap_or_else(|e| panic!("read the decision: {e:?}"));
    assert_eq!(decision, Some("APPROVED"), "{name}");
    c.bench_function(name, |b| {
        b.iter(|| {
            store
                .view(|tx| Ok(hubdouble_api_pulls::review_decision(tx, &issue, pull)))
                .unwrap_or_else(|e| panic!("read the decision: {e:?}"))
        });
    });
}

fn code_owner_rule() -> Ruleset {
    Ruleset {
        id: 7,
        node_id: node_id::entity(node_id::RULESET, 7),
        source_type: RulesetSource::Repository,
        source_id: 2,
        repo_id: Some(2),
        name: "code owners".to_owned(),
        target: RulesetTarget::Branch,
        enforcement: Enforcement::Active,
        bypass_actors: Vec::new(),
        conditions: Some(json!({"ref_name": {"include": ["~ALL"], "exclude": []}})),
        rules: vec![Rule {
            rule_type: "pull_request".to_owned(),
            parameters: Some(json!({"dismiss_stale_reviews_on_push": false,
                                    "require_code_owner_review": true,
                                    "require_last_push_approval": false,
                                    "required_approving_review_count": 0,
                                    "required_review_thread_resolution": false})),
        }],
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

fn one_more_pull(c: &mut Criterion) {
    let (store, git, _) = world();
    seed_git(&store, &git);
    let sig = Signature::seed();
    let owners: String = (1..=20000).fold("* @owner\n".to_owned(), |text, n| {
        text + &format!("/f{n}.txt @owner\n")
    });
    let (base, head) = store
        .update_quiet(|tx| {
            let main = git.resolve_ref(tx, 2, "refs/heads/main")?;
            let owned = git.commit(
                tx,
                2,
                1,
                "main",
                Some(main),
                &[FileChange::Write {
                    path: ".github/CODEOWNERS".into(),
                    mode: EntryMode::File,
                    data: owners.into_bytes().into(),
                }],
                "owners",
                &sig,
                &sig,
                false,
            )?;
            Ok((owned, git.resolve_ref(tx, 2, "refs/heads/feature")?))
        })
        .unwrap_or_else(|e| panic!("seed the code owners: {e:?}"));
    let open = |number: i64| {
        store
            .update_quiet(|tx| {
                open_pull(tx, number, (base, head));
                let issue = tx
                    .table::<Issues>()
                    .by_number(2, number)
                    .cloned()
                    .unwrap_or_else(|| panic!("pull {number}"));
                hubdouble_api_pulls::sync_refs(tx, &git, &issue)
            })
            .unwrap_or_else(|e| panic!("open pull {number}: {e:?}"));
    };
    for number in 1..=100 {
        open(number);
    }
    let mut number = 100;
    c.bench_function(
        "open_one_more_pull_beside_100_open_pulls_under_20000_codeowners_rules",
        |b| {
            b.iter(|| {
                number += 1;
                open(number);
            });
        },
    );
}

fn codeowners_changes(c: &mut Criterion) {
    let areas: String = (1..=1000).fold("* @owner\n".to_owned(), |text, n| {
        text + &format!("**/area-{n}/ @owner\n")
    });
    let files: Vec<String> = (1..=50)
        .map(|n| format!("src/area-{}/file.txt", n * 20))
        .collect();
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_10_pulls_of_50_files_with_1000_rules_that_start_with_a_wildcard",
        &areas,
        &files,
        10,
    );
    let lengths: String = (1..=1000).fold("* @owner\n".to_owned(), |text, n| {
        let run = "x".repeat(n);
        text + &format!("{run}* @owner\n*{run} @owner\n")
    });
    let deep = format!("y{}/", "x".repeat(48)).repeat(20);
    let files: Vec<String> = (1..=10).map(|n| format!("{deep}{n}.txt")).collect();
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_of_10_files_of_1000_bytes_with_2000_rules_of_distinct_lengths",
        &lengths,
        &files,
        1,
    );
    let shared: String = (1..=500).fold("* @owner\n".to_owned(), |text, n| {
        text + &format!("**/team-{n}-service/ @owner\n*/components/widget-{n}/** @owner\n")
    });
    let files: Vec<String> = (1..=25)
        .flat_map(|n| {
            [
                format!("src/team-{}-service/file.txt", n * 20),
                format!("ui/components/widget-{}/file.txt", n * 20),
            ]
        })
        .collect();
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_10_pulls_of_50_files_with_1000_wildcard_rules_that_share_a_suffix_or_a_segment",
        &shared,
        &files,
        10,
    );
    let long = "x".repeat(100);
    let rules: String = (1..=1000).fold("* @owner\n".to_owned(), |text, n| {
        text + &format!("*{long}t{n}* @owner\n")
    });
    let name = "x".repeat(255);
    let files: Vec<String> = (1..=10).map(|n| format!("src/d{n}/{name}")).collect();
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_of_10_files_with_1000_rules_that_share_a_long_literal",
        &rules,
        &files,
        1,
    );
    let own: String = (1..=20000).fold("* @owner\n".to_owned(), |text, n| {
        text + &format!("/f{n}.txt @owner\n")
    });
    let files: Vec<String> = (1..=20000).map(|n| format!("f{n}.txt")).collect();
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_of_20000_files_that_each_have_their_own_rule",
        &own,
        &files,
        1,
    );
    let same = "* @owner\n".repeat(2000);
    let files: Vec<String> = (1..=2000).map(|n| format!("f{n}.txt")).collect();
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_of_2000_files_under_2000_rules_of_one_pattern",
        &same,
        &files,
        1,
    );
    let shared = (1..=100).fold("* @owner\n".repeat(20000), |text, n| {
        text + &format!("/d{n}/ @owner\n")
    });
    let files: Vec<String> = (1..=100).map(|n| format!("d{n}/f.txt")).collect();
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_10_pulls_of_100_directories_under_20000_rules_of_one_pattern",
        &shared,
        &files,
        10,
    );
    let (owners, files) = shared_rules_and_own_rules(1024, 2000);
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_of_2000_files_under_1024_shared_rules_and_a_rule_each",
        &owners,
        &files,
        1,
    );
    let masks = (0..1_u32 << 16).fold(String::new(), |text, bits| {
        let mask: String = (0..16)
            .map(|bit| if bits >> bit & 1 == 1 { '?' } else { 'a' })
            .collect();
        text + &mask + " @owner\n"
    });
    let dir = "a".repeat(16);
    let files: Vec<String> = (1..=2000).map(|n| format!("{dir}/f{n}.txt")).collect();
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_of_2000_files_in_a_directory_that_65536_rules_match",
        &masks,
        &files,
        1,
    );
    let files: Vec<String> = (1..=2000).map(|n| format!("d{n}/{dir}/f.txt")).collect();
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_of_2000_directories_of_a_name_that_65536_rules_match",
        &masks,
        &files,
        1,
    );
    let crossing = masks
        .lines()
        .fold(String::new(), |text, line| text + "/p**/" + line + "\n");
    let files: Vec<String> = (1..=2000).map(|n| format!("p{n}/{dir}")).collect();
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_of_2000_files_that_65536_rules_across_directories_match",
        &crossing,
        &files,
        1,
    );
    let long = format!("/{}a @owner\n", "a/".repeat(999_999));
    let files: Vec<String> = (1..=10).map(|n| format!("a/f{n}.txt")).collect();
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_of_10_files_with_a_rule_of_1000000_segments",
        &long,
        &files,
        1,
    );
    let joined = format!("/{}x @owner\n", "a**/".repeat(100_000));
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_of_10_files_with_a_rule_that_repeats_a_double_star_slash_100000_times",
        &joined,
        &files,
        1,
    );
    let wide = (0..65_536).fold(String::new(), |text, n| {
        text + &format!("/p*/q{n} @owner\n")
    });
    let own = (0..2000).fold(wide, |text, n| text + &format!("/p{n}/own @owner\n"));
    let files: Vec<String> = (0..2000).map(|n| format!("p{n}/own")).collect();
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_of_2000_directories_that_65536_rules_of_one_glob_and_a_rule_each_match",
        &own,
        &files,
        1,
    );
    let globs = (0..1024_u32).fold(String::new(), |text, bits| {
        let glob: String = (0..10)
            .map(|bit| if bits >> bit & 1 == 1 { '?' } else { 'a' })
            .collect();
        (0..64).fold(text, |text, j| text + &format!("/{glob}/q{j} @owner\n"))
    });
    let files: Vec<String> = (0..20_000)
        .map(|n| format!("aaaaaaaaaa/f{n}.txt"))
        .collect();
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_of_20000_files_in_a_directory_that_1024_globs_of_64_rules_each_match",
        &globs,
        &files,
        1,
    );
    let (owners, files) = sibling_directories_under_globs(512, 2000);
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_of_2000_sibling_directories_that_512_globs_of_63_rules_each_match",
        &owners,
        &files,
        1,
    );
    codeowners_change_of_a_name_that_repeats_words(c);
    codeowners_change_beside_other_directories(c);
    codeowners_change_beside_closed_pulls(c);
}

fn codeowners_change_of_a_name_that_repeats_words(c: &mut Criterion) {
    let words: Vec<String> = (0..4096).map(|n| format!("w{n:04}")).collect();
    let rules = words.iter().fold("* @owner\n".to_owned(), |text, word| {
        text + &format!("/other/*{word}* @owner\n")
    });
    let (once, repeated) = words.split_at(3967);
    let name = repeated
        .iter()
        .zip((1..=129).rev())
        .flat_map(|(word, times)| std::iter::repeat_n(word.as_str(), times))
        .fold(once.join("-"), |name, word| name + "-" + word);
    codeowners_change_push(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_of_a_file_in_a_directory_of_4096_rules_and_a_file_elsewhere_whose_name_holds_their_words_and_fewer_copies_of_each_later_word",
        &rules,
        &["other/trigger.txt".to_owned(), format!("src/{name}")],
        1,
    );
}

fn codeowners_change_beside_other_directories(c: &mut Criterion) {
    for (root, place) in [
        ("", "other_directories"),
        ("shared/", "other_directories_under_the_same_root"),
    ] {
        let areas = (1..=20_000).fold(String::new(), |text, n| {
            text + &format!("/{root}area-{n}/ @owner\n")
        });
        let owners = format!("{areas}/{root}changes/ @owner\n");
        let (store, git, _) = world();
        seed_git(&store, &git);
        let tip = seed_codeowners(
            &store,
            &git,
            &owners,
            &[format!("{root}changes/1.txt")],
            100,
        );
        push_codeowners_back_and_forth(
            c,
            &format!(
                "push_a_codeowners_change_to_the_base_of_100_pulls_beside_20000_rules_of_{place}"
            ),
            (&store, &git),
            &owners,
            tip,
        );
    }
}

fn push_codeowners_back_and_forth(
    c: &mut Criterion,
    name: &str,
    (store, git): (&Store, &Git),
    owners: &str,
    tip: ObjectId,
) {
    let sig = Signature::seed();
    let [first, second] = store
        .update_quiet(|tx| {
            let commit = |tx: &mut hubdouble_store::TxMut<'_>, parent: ObjectId, n: u64| {
                git.commit(
                    tx,
                    2,
                    1,
                    "owners",
                    Some(parent),
                    &[owners_file(owners, n)],
                    "owners",
                    &sig,
                    &sig,
                    false,
                )
            };
            let first = commit(tx, tip, 1)?;
            let second = commit(tx, first, 2)?;
            git.update_ref(tx, 2, 1, "refs/heads/main", Some(tip), Some(first), false)?;
            Ok([first, second])
        })
        .unwrap_or_else(|e| panic!("write the owners: {e:?}"));
    let mut at = (first, second);
    c.bench_function(name, |b| {
        b.iter_custom(|iters| {
            let mut spent = Duration::ZERO;
            for _ in 0..iters {
                let started = Instant::now();
                store
                    .update_quiet(|tx| {
                        Ok(git.update_ref(
                            tx,
                            2,
                            1,
                            "refs/heads/main",
                            Some(at.0),
                            Some(at.1),
                            true,
                        )?)
                    })
                    .unwrap_or_else(|e| panic!("push the owners: {e:?}"));
                spent += started.elapsed();
                at = (at.1, at.0);
            }
            spent
        });
    });
}

fn owners_file(owners: &str, n: u64) -> FileChange {
    FileChange::Write {
        path: ".github/CODEOWNERS".into(),
        mode: EntryMode::File,
        data: format!("{owners}# {n}\n").into_bytes().into(),
    }
}

fn codeowners_change_push(
    c: &mut Criterion,
    name: &str,
    owners: &str,
    paths: &[String],
    pulls: i64,
) {
    let (store, git, _) = world();
    seed_git(&store, &git);
    let tip = seed_codeowners(&store, &git, owners, paths, pulls);
    push_codeowners_changes(c, name, (&store, &git), owners, tip);
}

fn codeowners_change_beside_closed_pulls(c: &mut Criterion) {
    let (store, git, _) = world();
    seed_git(&store, &git);
    let owners = "* @owner\n";
    let tip = seed_codeowners(&store, &git, owners, &["f.txt".to_owned()], 0);
    store
        .update_quiet(|tx| {
            let head = git.resolve_ref(tx, 2, "refs/heads/feature")?;
            for number in 1..=20_000 {
                open_pull(tx, number, (tip, head));
                let issue = tx
                    .table::<Issues>()
                    .by_number(2, number)
                    .cloned()
                    .unwrap_or_else(|| panic!("pull {number}"));
                hubdouble_api_pulls::sync_refs(tx, &git, &issue)?;
                let closed = Issue {
                    state: IssueState::Closed,
                    ..Issue::clone(&issue)
                };
                tx.table_mut::<Issues>().replace(closed.clone())?;
                hubdouble_api_pulls::sync_refs(tx, &git, &closed)?;
            }
            open_pull(tx, 20_001, (tip, head));
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the closed pulls: {e:?}"));
    push_codeowners_changes(
        c,
        "push_a_codeowners_change_to_the_base_of_a_pull_beside_20000_closed_pulls",
        (&store, &git),
        owners,
        tip,
    );
}

fn push_codeowners_changes(
    c: &mut Criterion,
    name: &str,
    (store, git): (&Store, &Git),
    owners: &str,
    tip: ObjectId,
) {
    let sig = Signature::seed();
    let mut n = 0;
    c.bench_function(name, |b| {
        b.iter_custom(|iters| {
            let mut spent = Duration::ZERO;
            for _ in 0..iters {
                n += 1;
                let next = store
                    .update_quiet(|tx| {
                        Ok(git.commit(
                            tx,
                            2,
                            1,
                            "owners",
                            Some(tip),
                            &[owners_file(owners, n)],
                            "owners",
                            &sig,
                            &sig,
                            false,
                        )?)
                    })
                    .unwrap_or_else(|e| panic!("write the owners: {e:?}"));
                let started = Instant::now();
                store
                    .update_quiet(|tx| {
                        Ok(git.update_ref(
                            tx,
                            2,
                            1,
                            "refs/heads/main",
                            Some(tip),
                            Some(next),
                            false,
                        )?)
                    })
                    .unwrap_or_else(|e| panic!("push the owners: {e:?}"));
                spent += started.elapsed();
                store
                    .update_quiet(|tx| {
                        for branch in ["refs/heads/main", "refs/heads/owners"] {
                            git.update_ref(tx, 2, 1, branch, Some(next), Some(tip), true)?;
                        }
                        Ok(())
                    })
                    .unwrap_or_else(|e| panic!("take back the owners: {e:?}"));
            }
            spent
        });
    });
}

fn seed_codeowners(
    store: &Store,
    git: &Git,
    owners: &str,
    paths: &[String],
    pulls: i64,
) -> ObjectId {
    let sig = Signature::seed();
    store
        .update_quiet(|tx| {
            let main = git.resolve_ref(tx, 2, "refs/heads/main")?;
            let owned = git.commit(
                tx,
                2,
                1,
                "main",
                Some(main),
                &[owners_file(owners, 0)],
                "owners",
                &sig,
                &sig,
                false,
            )?;
            git.update_ref(tx, 2, 1, "refs/heads/owners", None, Some(owned), false)?;
            let files: Vec<FileChange> = paths
                .iter()
                .map(|path| FileChange::Write {
                    path: path.as_str().into(),
                    mode: EntryMode::File,
                    data: b"change\n".to_vec().into(),
                })
                .collect();
            let feature = git.resolve_ref(tx, 2, "refs/heads/feature")?;
            let head = git.commit(
                tx,
                2,
                1,
                "feature",
                Some(feature),
                &files,
                "wide",
                &sig,
                &sig,
                false,
            )?;
            for number in 1..=pulls {
                open_pull(tx, number, (owned, head));
            }
            Ok(owned)
        })
        .unwrap_or_else(|e| panic!("seed the code owners: {e:?}"))
}

fn open_pull(tx: &mut hubdouble_store::TxMut<'_>, number: i64, (base, head): (ObjectId, ObjectId)) {
    let side = |ref_name: &str, sha: ObjectId| PullRef {
        repo_id: Some(2),
        ref_name: ref_name.to_owned(),
        sha: sha.to_string(),
    };
    let (id, pull_id) = (tx.next_id(), tx.next_id());
    tx.table_mut::<Issues>()
        .insert(Issue {
            id,
            node_id: node_id::entity(node_id::ISSUE, id),
            repo_id: 2,
            number,
            title: "feature".to_owned(),
            body: None,
            user_id: 1,
            state: IssueState::Open,
            state_reason: None,
            locked: false,
            active_lock_reason: None,
            label_ids: vec![],
            assignee_ids: vec![],
            closed_by: None,
            created_at: Timestamp::SEED,
            updated_at: Timestamp::SEED,
            closed_at: None,
            last_edited_at: None,
            pull: Some(Pull {
                id: pull_id,
                node_id: node_id::entity(node_id::PULL_REQUEST, pull_id),
                head: side("feature", head),
                base: side("main", base),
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
        })
        .unwrap_or_else(|e| panic!("open pull {number}: {e:?}"));
}

fn codeowners_base_push(c: &mut Criterion, name: &str, orphans: usize, owners: &str) {
    let (store, git, _) = world();
    seed_git(&store, &git);
    let sig = Signature::seed();
    let commit_of = |tree: ObjectId, parents: Vec<ObjectId>, message: &str| Commit {
        tree,
        parents,
        author: sig.clone(),
        committer: sig.clone(),
        message: message.to_owned(),
        gpg_signature: None,
    };
    let step = |tree: ObjectId, parent: ObjectId| commit_of(tree, vec![parent], "step\n");
    let (tree, tip) = store
        .update_quiet(|tx| {
            let owners = FileChange::Write {
                path: ".github/CODEOWNERS".into(),
                mode: EntryMode::File,
                data: owners.as_bytes().to_vec().into(),
            };
            let main = git.resolve_ref(tx, 2, "refs/heads/main")?;
            let owned = git.commit(
                tx,
                2,
                1,
                "main",
                Some(main),
                &[owners],
                "owners",
                &sig,
                &sig,
                false,
            )?;
            let ObjectData::Commit(commit) = git.object(tx, 2, owned)?.data else {
                panic!("{owned} is not a commit");
            };
            let mut parents = vec![owned];
            for n in 0..orphans {
                let orphan = commit_of(commit.tree, Vec::new(), &format!("orphan {n}\n"));
                parents.push(git.write_commit(tx, 2, &orphan)?);
            }
            let mut tip = if orphans == 0 {
                owned
            } else {
                git.write_commit(tx, 2, &commit_of(commit.tree, parents, "merge\n"))?
            };
            for _ in 0..5000 {
                tip = git.write_commit(tx, 2, &step(commit.tree, tip))?;
            }
            git.update_ref(tx, 2, 1, "refs/heads/main", Some(owned), Some(tip), false)?;
            let head = git.resolve_ref(tx, 2, "refs/heads/feature")?;
            for number in 1..=100 {
                open_pull(tx, number, (tip, head));
            }
            Ok((commit.tree, tip))
        })
        .unwrap_or_else(|e| panic!("seed the base history: {e:?}"));
    let mut n = 0;
    c.bench_function(name, |b| {
        b.iter_custom(|iters| {
            let mut spent = Duration::ZERO;
            for _ in 0..iters {
                n += 1;
                let step = commit_of(tree, vec![tip], &format!("step {n}\n"));
                let next = store
                    .update_quiet(|tx| Ok(git.write_commit(tx, 2, &step)?))
                    .unwrap_or_else(|e| panic!("write a step: {e:?}"));
                let started = Instant::now();
                store
                    .update_quiet(|tx| {
                        Ok(git.update_ref(
                            tx,
                            2,
                            1,
                            "refs/heads/main",
                            Some(tip),
                            Some(next),
                            false,
                        )?)
                    })
                    .unwrap_or_else(|e| panic!("push the step: {e:?}"));
                spent += started.elapsed();
                store
                    .update_quiet(|tx| {
                        Ok(git.update_ref(
                            tx,
                            2,
                            1,
                            "refs/heads/main",
                            Some(next),
                            Some(tip),
                            true,
                        )?)
                    })
                    .unwrap_or_else(|e| panic!("take back the step: {e:?}"));
            }
            spent
        });
    });
}

criterion_group!(benches, bench);
criterion_main!(benches);
