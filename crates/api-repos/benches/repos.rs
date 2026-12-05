use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::hint::black_box;
use std::sync::Arc;

use bytes::Bytes;
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use http::header::{CONTENT_TYPE, HeaderValue};
use http::{HeaderMap, Method};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_api_repos::{release_short_description, version_order};
use hubdouble_auth::Actor;
use hubdouble_git::{EntryMode, FileChange, Git, GitBuilder, ObjectId, ReadJobs, Signature};
use hubdouble_model::{
    Account, AccountKind, ApiError, Issue, IssueState, ManualClock, Pull, PullRef, Release, Repo,
    SquashMergeCommitMessage, SquashMergeCommitTitle, Timestamp, Token, TokenKind, Visibility,
    glob, node_id, ref_matches,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query, Registry, Reply};
use hubdouble_store::{Accounts, Issues, Releases, Repos, Store, StoreBuilder};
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

const RELEASES: usize = 1_000;
const COMMITS: usize = 1_000;
const ASSETS: usize = 1_000;
const LISTED_ASSETS: usize = 20;
const PAGE: usize = 100;
const TAG_EVERY: usize = 100;

struct World {
    store: Store,
    git: Git,
    rest: Registry,
    clock: Arc<ManualClock>,
    urls: Urls,
    actor: Actor,
    repo: Arc<Repo>,
}

fn writer() -> Actor {
    Actor::User {
        user: Arc::new(owner()),
        token: Arc::new(Token {
            id: 5,
            token: String::new(),
            kind: TokenKind::Personal,
            app_id: None,
            installation_id: None,
            user_id: Some(2),
            repo_ids: None,
            permissions: BTreeMap::new(),
            scopes: vec!["repo".into(), "workflow".into()],
            expires_at: None,
            revoked: false,
            owner_seeded: false,
            created_at: Timestamp::SEED,
        }),
    }
}

fn merged_pull(repo_id: i64, number: i64, id: i64, commit: ObjectId) -> Issue {
    let side = |name: &str| PullRef {
        repo_id: Some(repo_id),
        ref_name: name.to_owned(),
        sha: commit.to_string(),
    };
    Issue {
        id,
        node_id: node_id::entity(node_id::ISSUE, id),
        repo_id,
        number,
        title: format!("Change number {number}"),
        body: None,
        user_id: 2,
        state: IssueState::Closed,
        state_reason: None,
        locked: false,
        active_lock_reason: None,
        label_ids: Vec::new(),
        assignee_ids: Vec::new(),
        closed_by: Some(2),
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
        closed_at: Some(Timestamp::SEED),
        last_edited_at: None,
        pull: Some(Pull {
            id: id + 1,
            node_id: node_id::entity(node_id::PULL_REQUEST, id + 1),
            head: side(&format!("change-{number}")),
            base: side("main"),
            draft: false,
            merged_at: Some(Timestamp::SEED.plus_seconds(number)),
            merge_commit_sha: Some(commit.to_string()),
            merged_by: Some(2),
            mergeable: None,
            rebaseable: None,
            maintainer_can_modify: false,
            requested_reviewers: Vec::new(),
            requested_teams: Vec::new(),
        }),
    }
}

impl World {
    fn new() -> (World, Vec<ObjectId>) {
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
        let author = Signature::seed();
        let commits = store
            .update(|tx| {
                tx.table_mut::<Accounts>().insert(owner())?;
                tx.table_mut::<Repos>().insert(repository(1, None))?;
                let mut commits = Vec::with_capacity(COMMITS);
                let mut parent = None;
                for n in 0..COMMITS {
                    let change = FileChange::Write {
                        path: format!("src/file-{n}.txt"),
                        data: Arc::from(format!("change {n}\n").into_bytes()),
                        mode: EntryMode::File,
                    };
                    let id = git.commit(
                        tx,
                        1,
                        2,
                        "main",
                        parent,
                        &[change],
                        &format!("change {n}"),
                        &author,
                        &author,
                        false,
                    )?;
                    commits.push(id);
                    parent = Some(id);
                }
                for (n, commit) in commits.iter().enumerate() {
                    let number = i64::try_from(n).unwrap_or(i64::MAX) + 1;
                    let id = tx.next_id();
                    tx.next_id();
                    tx.table_mut::<Issues>()
                        .insert(merged_pull(1, number, id, *commit))?;
                }
                Ok(commits)
            })
            .unwrap_or_else(|e| panic!("{e}"));
        let (urls, repo) = store
            .view(|tx| {
                Ok((
                    Urls::new(tx.config(), ""),
                    tx.table::<Repos>().get(1).cloned(),
                ))
            })
            .unwrap_or_else(|e| panic!("{e}"));
        let world = World {
            store,
            git,
            rest,
            clock,
            urls,
            actor: writer(),
            repo: repo.unwrap_or_else(|| panic!("repo-1")),
        };
        (world, commits)
    }

    fn call(
        &self,
        method: &Method,
        path: &str,
        query: &str,
        body: &Bytes,
        headers: &HeaderMap,
    ) -> Reply {
        let route = self
            .rest
            .route(method, path)
            .unwrap_or_else(|| panic!("{path}"));
        let entry = route.entry.unwrap_or_else(|| panic!("{path}"));
        let query = Query::parse(query);
        let run = |access: Access<'_>| -> Result<Reply, ApiError> {
            let read_jobs = ReadJobs::default();
            let mut ctx = Ctx::new(Parts {
                operation_id: entry.operation_id,
                path,
                params: &route.params,
                query: &query,
                headers,
                body,
                actor: black_box(&self.actor),
                repo: Some(&self.repo),
                git: &self.git,
                read_jobs: &read_jobs,
                access,
                clock: self.clock.as_ref(),
                urls: &self.urls,
            });
            (entry.handler)(&mut ctx)
        };
        if *method == Method::GET {
            self.store.view(|tx| run(Access::Read(tx)))
        } else {
            self.store.update(|tx| run(Access::Write(tx.reborrow())))
        }
        .unwrap_or_else(|e| panic!("{method} {path}: {e}"))
    }

    fn upload(&self, release: i64, name: &str, data: &Bytes) -> Reply {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/gzip"));
        let path = format!("{RELEASES_PATH}/{release}/assets");
        self.call(
            &Method::POST,
            &path,
            &format!("name={name}"),
            data,
            &headers,
        )
    }
}

const RELEASES_PATH: &str = "/repos/hubot/repo-1/releases";

fn release_row(id: i64, n: usize, commit: ObjectId) -> Release {
    Release {
        id,
        node_id: node_id::entity(node_id::RELEASE, id),
        repo_id: 1,
        tag_name: format!("v1.{n}.0"),
        target_commitish: commit.to_string(),
        name: Some(format!("Release {n}")),
        body: Some(format!("Notes of release {n}.")),
        draft: false,
        prerelease: false,
        author_id: 2,
        created_at: Timestamp::SEED,
        published_at: Some(Timestamp::SEED),
        updated_at: Timestamp::SEED,
    }
}

fn seed_releases(world: &World, commits: &[ObjectId]) -> Vec<i64> {
    world
        .store
        .update(|tx| {
            let mut ids = Vec::with_capacity(RELEASES);
            for (n, commit) in commits.iter().enumerate() {
                let id = tx.next_id();
                tx.table_mut::<Releases>()
                    .insert(release_row(id, n, *commit))?;
                if n % TAG_EVERY == 0 {
                    let tag = format!("refs/tags/v1.{n}.0");
                    world
                        .git
                        .update_ref(tx, 1, 2, &tag, None, Some(*commit), false)?;
                }
                ids.push(id);
            }
            Ok(ids)
        })
        .unwrap_or_else(|e| panic!("{e}"))
}

fn release_routes(c: &mut Criterion) {
    let (world, commits) = World::new();
    let ids = seed_releases(&world, &commits);
    let small = Bytes::from_static(b"asset bytes");
    let full = ids[0];
    for n in 0..ASSETS {
        world.upload(full, &format!("asset-{n}.tar.gz"), &small);
    }
    for id in ids.iter().rev().take(PAGE) {
        for n in 0..LISTED_ASSETS {
            world.upload(*id, &format!("build-{n}.tar.gz"), &small);
        }
    }
    let (empty, none) = (Bytes::new(), HeaderMap::new());
    let one = format!("{RELEASES_PATH}/{full}");
    c.bench_function(
        &format!("GET /repos/{{owner}}/{{repo}}/releases/{{release_id}} of {ASSETS} assets"),
        |b| b.iter(|| world.call(&Method::GET, &one, "", &empty, &none)),
    );
    let latest = format!("{RELEASES_PATH}/latest");
    c.bench_function(
        &format!("GET /repos/{{owner}}/{{repo}}/releases/latest of {RELEASES} releases by date and version"),
        |b| b.iter(|| world.call(&Method::GET, &latest, "", &empty, &none)),
    );
    let assets = format!("{one}/assets");
    for per_page in ["per_page=30", "per_page=100"] {
        let name = format!(
            "GET /repos/{{owner}}/{{repo}}/releases/{{release_id}}/assets of {ASSETS}, {per_page}"
        );
        c.bench_function(&name, |b| {
            b.iter(|| world.call(&Method::GET, &assets, per_page, &empty, &none));
        });
    }
    c.bench_function(
        &format!(
            "GET /repos/{{owner}}/{{repo}}/releases of {RELEASES} with {LISTED_ASSETS} assets each, per_page={PAGE}"
        ),
        |b| b.iter(|| world.call(&Method::GET, RELEASES_PATH, "per_page=100", &empty, &none)),
    );
    let notes = Bytes::from(
        json!({"tag_name": "v2.0.0", "target_commitish": "main", "previous_tag_name": "v1.0.0"})
            .to_string(),
    );
    let generate = format!("{RELEASES_PATH}/generate-notes");
    c.bench_function(
        &format!(
            "POST /repos/{{owner}}/{{repo}}/releases/generate-notes over {COMMITS} commits and {COMMITS} merged pull requests"
        ),
        |b| b.iter(|| world.call(&Method::POST, &generate, "", &notes, &none)),
    );
    let tags = RELEASES / TAG_EVERY;
    let found = Bytes::from(json!({"tag_name": "v2.0.0", "target_commitish": "main"}).to_string());
    c.bench_function(
        &format!(
            "POST /repos/{{owner}}/{{repo}}/releases/generate-notes finding the previous of {RELEASES} releases, {tags} tagged, over {COMMITS} commits"
        ),
        |b| b.iter(|| world.call(&Method::POST, &generate, "", &found, &none)),
    );
    let newest: Vec<i64> = ids.iter().rev().take(PAGE).copied().collect();
    release_drafts(c, &world, &newest);
    let listed = ids.last().copied().unwrap_or_default();
    release_writes(c, &world, (full, listed));
}

fn release_drafts(c: &mut Criterion, world: &World, newest: &[i64]) {
    let published = world.store.snapshot();
    world
        .store
        .update(|tx| {
            for id in newest {
                let row = tx.table::<Releases>().get(*id).cloned();
                if let Some(row) = row {
                    let mut draft = Release::clone(&row);
                    draft.draft = true;
                    draft.published_at = None;
                    tx.table_mut::<Releases>().replace(draft)?;
                }
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    let (empty, none) = (Bytes::new(), HeaderMap::new());
    c.bench_function(
        &format!(
            "GET /repos/{{owner}}/{{repo}}/releases of {RELEASES} with {PAGE} drafts of {LISTED_ASSETS} assets each, per_page={PAGE}"
        ),
        |b| b.iter(|| world.call(&Method::GET, RELEASES_PATH, "per_page=100", &empty, &none)),
    );
    world.store.restore(&published);
}

fn release_writes(c: &mut Criterion, world: &World, (full, listed): (i64, i64)) {
    world
        .store
        .update(|tx| {
            let main = world.git.resolve_ref(tx, 1, "refs/heads/main")?;
            world
                .git
                .update_ref(tx, 1, 2, "refs/tags/v3.0.0-rc.1", None, Some(main), false)?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    let snapshot = world.store.snapshot();
    let none = HeaderMap::new();
    let tagged = Bytes::from(json!({"tag_name": "v3.0.0-rc.1", "prerelease": true}).to_string());
    c.bench_function(
        &format!(
            "POST /repos/{{owner}}/{{repo}}/releases of a tag that exists beside {RELEASES} releases and {} tags",
            RELEASES / TAG_EVERY + 1
        ),
        |b| {
            b.iter_batched(
                || world.store.restore(&snapshot),
                |()| world.call(&Method::POST, RELEASES_PATH, "", &tagged, &none),
                BatchSize::PerIteration,
            );
        },
    );
    let mebibyte = Bytes::from(vec![7u8; 1 << 20]);
    c.bench_function(
        &format!(
            "POST /repos/{{owner}}/{{repo}}/releases/{{release_id}}/assets of 1 MiB beside {LISTED_ASSETS} assets"
        ),
        |b| {
            b.iter_batched(
                || world.store.restore(&snapshot),
                |()| world.upload(listed, "big.tar.gz", &mebibyte),
                BatchSize::PerIteration,
            );
        },
    );
    let create = Bytes::from(
        json!({"tag_name": "v3.0.0", "target_commitish": "main", "name": "Three",
               "body": "Notes of release three."})
        .to_string(),
    );
    c.bench_function(
        &format!(
            "POST /repos/{{owner}}/{{repo}}/releases of a new tag beside {RELEASES} releases and {} tags",
            RELEASES / TAG_EVERY + 1
        ),
        |b| {
            b.iter_batched(
                || world.store.restore(&snapshot),
                |()| world.call(&Method::POST, RELEASES_PATH, "", &create, &none),
                BatchSize::PerIteration,
            );
        },
    );
    let one = format!("{RELEASES_PATH}/{full}");
    let rename = Bytes::from(json!({"name": "Renamed", "body": "New notes."}).to_string());
    c.bench_function(
        &format!("PATCH /repos/{{owner}}/{{repo}}/releases/{{release_id}} of the name and body, {ASSETS} assets"),
        |b| {
            b.iter_batched(
                || world.store.restore(&snapshot),
                |()| world.call(&Method::PATCH, &one, "", &rename, &none),
                BatchSize::PerIteration,
            );
        },
    );
    let empty = Bytes::new();
    c.bench_function(
        &format!("DELETE /repos/{{owner}}/{{repo}}/releases/{{release_id}} of {ASSETS} assets"),
        |b| {
            b.iter_batched(
                || world.store.restore(&snapshot),
                |()| world.call(&Method::DELETE, &one, "", &empty, &none),
                BatchSize::PerIteration,
            );
        },
    );
}

criterion_group!(
    benches,
    branch_rule_matching,
    release_routes,
    release_short_descriptions,
    repository_reads,
    tag_ordering
);
criterion_main!(benches);
