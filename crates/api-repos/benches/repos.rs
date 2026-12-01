use std::fmt::Write as _;
use std::hint::black_box;
use std::sync::Arc;

use bytes::Bytes;
use criterion::{Criterion, criterion_group, criterion_main};
use http::{HeaderMap, Method};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_api_repos::{release_short_description, version_order};
use hubdouble_auth::Actor;
use hubdouble_git::{GitBuilder, ReadJobs};
use hubdouble_model::{
    Account, AccountKind, ManualClock, Repo, SquashMergeCommitMessage, SquashMergeCommitTitle,
    Timestamp, Visibility, glob, node_id, ref_matches,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query, Registry};
use hubdouble_store::{Accounts, Repos, StoreBuilder};
use serde_json::json;

fn owner() -> Account {
    Account {
        id: 2,
        node_id: node_id::entity(node_id::USER, 2),
        login: "hubot".into(),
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

fn repository(id: i64, fork_of: Option<i64>) -> Repo {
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
        fork_of,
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

fn repository_reads(c: &mut Criterion) {
    repository_read(
        c,
        "repository read of a fork in a network of 11 among 100000 repositories",
        |id| (1_001..=1_010).contains(&id).then_some(id - 1),
    );
    repository_read(
        c,
        "repository read of a fork in a network of 10001 among 100000 repositories",
        |id| (1_001..=11_000).contains(&id).then_some(1_000),
    );
}

fn repository_read(c: &mut Criterion, name: &str, fork_of: impl Fn(i64) -> Option<i64>) {
    let mut builder = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut builder);
    let mut rest = Registry::new();
    hubdouble_api_repos::register(&mut Registrar {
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
    store
        .update(|tx| {
            tx.table_mut::<Accounts>().insert(owner())?;
            let mut repos = tx.table_mut::<Repos>();
            for id in 1_000..101_000 {
                repos.insert(repository(id, fork_of(id)))?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    let (urls, repo) = store
        .view(|tx| {
            let repo = tx.table::<Repos>().get(1_005).cloned();
            Ok((Urls::new(tx.config(), ""), repo))
        })
        .unwrap_or_else(|e| panic!("{e}"));
    let repo = repo.unwrap_or_else(|| panic!("repo-1005"));
    let (headers, body, query) = (HeaderMap::new(), Bytes::new(), Query::parse(""));
    let actor = Actor::Anonymous;
    let path = "/repos/hubot/repo-1005";
    let route = rest
        .route(&Method::GET, path)
        .unwrap_or_else(|| panic!("{path}"));
    let entry = route.entry.unwrap_or_else(|| panic!("{path}"));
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
                        actor: black_box(&actor),
                        repo: Some(&repo),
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

fn branch_rule_matching(c: &mut Criterion) {
    c.bench_function("ruleset glob on a nested branch", |b| {
        b.iter(|| {
            black_box(glob(
                black_box("refs/heads/releases/**/*"),
                black_box("refs/heads/releases/v5/v5.1/hotfix"),
            ))
        });
    });
    let stars = format!("{}c*b", "a*".repeat(15));
    let deep = format!("{}c/*b", "**/".repeat(7));
    let long_ref = format!("{}b", "a".repeat(254));
    let long_path = format!("{}ab", "a/".repeat(126));
    c.bench_function("ruleset glob that backtracks on stars and fails", |b| {
        b.iter(|| {
            black_box(glob(black_box(&stars), black_box(&long_ref)))
                || black_box(glob(black_box(&deep), black_box(&long_path)))
        });
    });
    let conditions = json!({"ref_name": {
        "include": ["~DEFAULT_BRANCH", "refs/heads/release/*", "refs/heads/prompts/**"],
        "exclude": ["refs/heads/release/old-*"],
    }});
    c.bench_function("ruleset ref_name condition", |b| {
        b.iter(|| {
            black_box(ref_matches(
                Some(black_box(&conditions)),
                black_box("prompts/proposal-1"),
                "main",
            ))
        });
    });
}

fn release_short_descriptions(c: &mut Criterion) {
    let changelog = format!(
        "## What's Changed\n{}\n\n```rust\nfn main() {{}}\n```\n\n\
         [![ci](https://img.shields.io/badge/ci-passing-green)](https://ci.test)\n\n\
         | a | b |\n|---|---|\n| 1 | 2 |\n\n\
         **Full Changelog**: https://github.com/acme/public/compare/v1.0.0...v1.1.0",
        (1..=40)
            .map(|n| format!(
                "* fix the parser by @alice in https://github.com/acme/public/pull/{n}"
            ))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let ampersands = format!("<a title=\"{}\">x</a>", "&".repeat(125_000));
    let filled = |head: String, unit: &str| {
        let mut body = head;
        while body.len() + unit.len() <= 125_000 {
            body.push_str(unit);
        }
        body
    };
    let wide = filled(
        format!("{}|\n{}|\n", "|a".repeat(400), "|-".repeat(400)),
        "a\n",
    );
    let note = format!(
        "{}|\n    {}|\n{}\n",
        "|a".repeat(100),
        "|-".repeat(100),
        "    a\n".repeat(5)
    );
    let (mut references, mut notes) = (String::new(), String::new());
    for i in 0..270 {
        let _ = write!(references, "[^{i}]");
        let _ = write!(notes, "[^{i}]: {note}");
    }
    let notes = format!("{references}\n\n{notes}");
    for (name, body) in [
        ("release short description of a changelog", changelog),
        (
            "release short description of 125,000 ampersands in an attribute",
            ampersands,
        ),
        (
            "release short description of a 400 column table of 125,000 characters",
            wide,
        ),
        (
            "release short description of 270 footnotes that each hold a table",
            notes,
        ),
    ] {
        c.bench_function(name, |b| {
            b.iter(|| {
                black_box(release_short_description(
                    black_box(&body),
                    "https://github.com",
                    "acme",
                    "public",
                    "v1.1.0",
                ))
            });
        });
    }
}

fn tag_ordering(c: &mut Criterion) {
    let names: Vec<String> = (0..1000)
        .map(|n| format!("v{}.{}.{}", n % 7, (n * 37) % 101, (n * 13) % 17))
        .collect();
    c.bench_function("version order of 1000 tag names", |b| {
        b.iter(|| {
            let mut sorted = black_box(&names).clone();
            sorted.sort_by(|a, b| version_order(b, a));
            sorted
        });
    });
}

criterion_group!(
    benches,
    branch_rule_matching,
    release_short_descriptions,
    repository_reads,
    tag_ordering
);
criterion_main!(benches);
