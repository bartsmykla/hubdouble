use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::hint::black_box;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use http::header::ACCEPT;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_api_gitdata::{branch_order, codeowners, decode_base64, wrapped_base64};
use hubdouble_auth::Actor;
use hubdouble_git::{EntryMode, FileChange, Git, GitBuilder, ObjectId, ReadJobs, Signature};
use hubdouble_model::{
    Account, AccountKind, ApiError, Enforcement, ManualClock, Repo, Rule, Ruleset, RulesetSource,
    RulesetTarget, SquashMergeCommitMessage, SquashMergeCommitTitle, Timestamp, Token, TokenKind,
    Visibility, node_id,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query, Registry};
use hubdouble_store::{Accounts, Repos, Rulesets, Store, StoreBuilder, TxMut};
use serde_json::json;

fn file_contents(c: &mut Criterion) {
    let data: Vec<u8> = (0..64 * 1024)
        .map(|i| u8::try_from(i % 251).unwrap_or(0))
        .collect();
    let encoded = wrapped_base64(&data);
    let mut group = c.benchmark_group("contents");
    group.throughput(Throughput::Bytes(data.len() as u64));
    group.bench_function("encode a 64 KiB file", |b| {
        b.iter(|| wrapped_base64(black_box(&data)));
    });
    group.bench_function("decode a 64 KiB blob", |b| {
        b.iter(|| decode_base64(black_box(&encoded)));
    });
    group.finish();
}

fn codeowners_rules(c: &mut Criterion) {
    let text = (1..=20_000).fold(String::new(), |mut text, n| {
        let _ = writeln!(text, "/shared/area-{n}/ @alice");
        text
    });
    let mut group = c.benchmark_group("codeowners");
    group.throughput(Throughput::Bytes(text.len() as u64));
    group.bench_function("read the rules of a 20000-rule file", |b| {
        b.iter(|| codeowners::spans(black_box(&text)).count());
    });
    group.finish();
}

fn tag_signatures(c: &mut Criterion) {
    let mut message = (1..=1_000).fold(String::new(), |mut text, n| {
        let _ = writeln!(text, "- change {n} of the release notes, one line each");
        text
    });
    let unsigned = message.clone();
    message.push_str(
        "-----BEGIN PGP SIGNATURE-----\n\niQIzBAABCAAd\n=Mj7Z\n-----END PGP SIGNATURE-----\n",
    );
    let mut group = c.benchmark_group("tags");
    group.throughput(Throughput::Bytes(message.len() as u64));
    group.bench_function("find the signature of a signed tag message", |b| {
        b.iter(|| hubdouble_api_gitdata::signature_start(black_box(&message)));
    });
    group.bench_function("find no signature in an unsigned tag message", |b| {
        b.iter(|| hubdouble_api_gitdata::signature_start(black_box(&unsigned)));
    });
    group.finish();
}

fn branch_list_order(c: &mut Criterion) {
    let names: Vec<String> = (1..=5_000)
        .map(|n| format!("refs/heads/{}-fix-issue-{n}/part-{}", n % 97, n % 13))
        .collect();
    let mut group = c.benchmark_group("branches");
    group.throughput(Throughput::Elements(names.len() as u64));
    group.bench_function("sort 5000 branch names in list order", |b| {
        b.iter(|| {
            let mut sorted: Vec<&str> = black_box(&names).iter().map(String::as_str).collect();
            sorted.sort_by(|a, b| branch_order(a, b));
            sorted
        });
    });
    group.finish();
}

const OWNER: i64 = 1;
const FORK_OWNER: i64 = 2;
const REPO: i64 = 3;
const FORK: i64 = 4;
const BRANCHES: usize = 5_000;
const FILES: usize = 1_000;

struct World {
    store: Store,
    git: Git,
    rest: Registry,
    owner: Actor,
    fork_owner: Actor,
    repo: Arc<Repo>,
    fork: Arc<Repo>,
    main: ObjectId,
}

fn account(id: i64, login: &str) -> Account {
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

fn repository(id: i64, owner_id: i64, fork_of: Option<i64>) -> Repo {
    Repo {
        id,
        node_id: node_id::entity(node_id::REPOSITORY, id),
        owner_id,
        name: "public".into(),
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

fn ruleset(id: i64, include: &str, rule: &str) -> Ruleset {
    Ruleset {
        id,
        node_id: node_id::entity("RRS", id),
        source_type: RulesetSource::Repository,
        source_id: REPO,
        repo_id: Some(REPO),
        name: format!("ruleset {id}"),
        target: RulesetTarget::Branch,
        enforcement: Enforcement::Active,
        bypass_actors: Vec::new(),
        conditions: Some(json!({"ref_name": {"include": [include], "exclude": []}})),
        rules: vec![Rule {
            rule_type: rule.into(),
            parameters: None,
        }],
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

fn readme(sections: usize) -> String {
    (1..=sections).fold(String::from("# Demo\n\n"), |mut text, n| {
        let _ = write!(
            text,
            "## Section {n}\n\nSome *text* with a [link](https://example.com/{n}) and `code`.\n\n- one\n- two\n\n"
        );
        text
    })
}

fn write_file(path: String, text: &str) -> FileChange {
    FileChange::Write {
        path,
        data: Arc::from(text.as_bytes()),
        mode: EntryMode::File,
    }
}

fn seed(tx: &mut TxMut<'_>, git: &Git) -> Result<ObjectId, ApiError> {
    tx.table_mut::<Accounts>().insert(account(OWNER, "alice"))?;
    tx.table_mut::<Accounts>()
        .insert(account(FORK_OWNER, "bob"))?;
    tx.table_mut::<Repos>()
        .insert(repository(REPO, OWNER, None))?;
    tx.table_mut::<Repos>()
        .insert(repository(FORK, FORK_OWNER, Some(REPO)))?;
    let mut files: Vec<FileChange> = (0..FILES)
        .map(|i| {
            write_file(
                format!("src/file-{i}.rs"),
                &format!("pub fn f{i}() -> usize {{ {i} }}\n").repeat(8),
            )
        })
        .collect();
    files.push(write_file("README.md".into(), &readme(200)));
    files.push(write_file("docs/README.md".into(), &readme(40)));
    let sig = Signature::seed();
    let first = git.commit(
        tx, REPO, OWNER, "main", None, &files, "initial", &sig, &sig, false,
    )?;
    let change = [write_file("src/file-0.rs".into(), "pub fn f0() {}\n")];
    let main = git.commit(
        tx,
        REPO,
        OWNER,
        "main",
        Some(first),
        &change,
        "update",
        &sig,
        &sig,
        false,
    )?;
    for n in 0..BRANCHES {
        let target = if n % 100 == 0 { main } else { first };
        git.update_ref(
            tx,
            REPO,
            OWNER,
            &format!("refs/heads/feature-{n}"),
            None,
            Some(target),
            false,
        )?;
    }
    git.update_ref(
        tx,
        REPO,
        OWNER,
        "refs/heads/diverged",
        None,
        Some(main),
        false,
    )?;
    git.update_ref(
        tx,
        FORK,
        FORK_OWNER,
        "refs/heads/main",
        None,
        Some(first),
        false,
    )?;
    git.update_ref(
        tx,
        FORK,
        FORK_OWNER,
        "refs/heads/diverged",
        None,
        Some(first),
        false,
    )?;
    let own = [write_file("src/fork.rs".into(), "pub fn fork() {}\n")];
    git.commit(
        tx,
        FORK,
        FORK_OWNER,
        "diverged",
        Some(first),
        &own,
        "fork change",
        &sig,
        &sig,
        false,
    )?;
    tx.table_mut::<Rulesets>()
        .insert(ruleset(10, "~DEFAULT_BRANCH", "deletion"))?;
    tx.table_mut::<Rulesets>()
        .insert(ruleset(11, "refs/heads/release/*", "non_fast_forward"))?;
    Ok(main)
}

fn personal(store: &Store, user: i64) -> Actor {
    store
        .view(|tx| {
            let user = tx
                .table::<Accounts>()
                .get(user)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            let token = Arc::new(Token {
                id: 100 + user.id,
                token: format!("bench-{}", user.id),
                kind: TokenKind::Personal,
                user_id: Some(user.id),
                app_id: None,
                installation_id: None,
                permissions: BTreeMap::new(),
                repo_ids: None,
                scopes: vec!["repo".into(), "workflow".into()],
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: Timestamp::SEED,
            });
            Ok(Actor::User { token, user })
        })
        .unwrap_or_else(|e| panic!("{e}"))
}

fn world() -> World {
    let mut builder = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut builder);
    git.clock(Arc::new(ManualClock::new(Timestamp::SEED)));
    let mut rest = Registry::new();
    hubdouble_api_gitdata::register(&mut Registrar {
        store: &mut builder,
        rest: &mut rest,
        gql: &mut hubdouble_gql::Registry::new(),
        git: &mut git,
        admin: &mut Admin::new(),
    });
    let git = git.build();
    let store = builder.build();
    let main = store
        .update_quiet(|tx| seed(tx, &git))
        .unwrap_or_else(|e| panic!("{e}"));
    let repos = store
        .view(|tx| {
            let get = |id| tx.table::<Repos>().get(id).cloned();
            get(REPO).zip(get(FORK)).ok_or_else(ApiError::not_found)
        })
        .unwrap_or_else(|e| panic!("{e}"));
    World {
        owner: personal(&store, OWNER),
        fork_owner: personal(&store, FORK_OWNER),
        store,
        git,
        rest,
        repo: repos.0,
        fork: repos.1,
        main,
    }
}

fn blob(w: &World, path: &str) -> String {
    w.store
        .view(|tx| Ok(w.git.expression(tx, REPO, &format!("main:{path}"))?.id))
        .unwrap_or_else(|e| panic!("{e}"))
        .to_string()
}

fn read_route(
    c: &mut Criterion,
    w: &World,
    name: &str,
    (path, query, accept, marker): (&str, &str, &'static str, &str),
) {
    let route = w
        .rest
        .route(&Method::GET, path)
        .unwrap_or_else(|| panic!("{path}"));
    let entry = route.entry.unwrap_or_else(|| panic!("{path}"));
    let clock = ManualClock::new(Timestamp::SEED);
    let urls = w
        .store
        .view(|tx| Ok(Urls::new(tx.config(), "")))
        .unwrap_or_else(|e| panic!("{e}"));
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static(accept));
    let query = Query::parse(query);
    let body = Bytes::new();
    let run = || {
        w.store.view(|tx| {
            let read_jobs = ReadJobs::default();
            let mut ctx = Ctx::new(Parts {
                operation_id: entry.operation_id,
                path,
                params: &route.params,
                query: &query,
                headers: &headers,
                body: &body,
                actor: black_box(&w.owner),
                repo: Some(&w.repo),
                git: &w.git,
                read_jobs: &read_jobs,
                access: Access::Read(tx),
                clock: &clock,
                urls: &urls,
            });
            (entry.handler)(&mut ctx).map(|reply| (reply.status, reply.body))
        })
    };
    check(name, run().ok(), marker);
    c.bench_function(name, |b| b.iter(run));
}

fn check(name: &str, answer: Option<(StatusCode, Bytes)>, marker: &str) {
    match answer {
        Some((status, body))
            if status.is_success() && String::from_utf8_lossy(&body).contains(marker) => {}
        other => panic!("{name}: {other:?}"),
    }
}

fn write_route(
    c: &mut Criterion,
    w: &World,
    name: &str,
    (method, path, body, marker): (Method, &str, String, &str),
    (actor, repo): (&Actor, &Arc<Repo>),
) {
    let route = w
        .rest
        .route(&method, path)
        .unwrap_or_else(|| panic!("{path}"));
    let entry = route.entry.unwrap_or_else(|| panic!("{path}"));
    let clock = ManualClock::new(Timestamp::SEED);
    let urls = w
        .store
        .view(|tx| Ok(Urls::new(tx.config(), "")))
        .unwrap_or_else(|e| panic!("{e}"));
    let headers = HeaderMap::new();
    let query = Query::default();
    let body = Bytes::from(body);
    let run = || {
        let mut status = None;
        let _ = w.store.update_quiet(|tx| {
            let read_jobs = ReadJobs::default();
            let reply = (entry.handler)(&mut Ctx::new(Parts {
                operation_id: entry.operation_id,
                path,
                params: &route.params,
                query: &query,
                headers: &headers,
                body: &body,
                actor: black_box(actor),
                repo: Some(repo),
                git: &w.git,
                read_jobs: &read_jobs,
                access: Access::Write(tx.reborrow()),
                clock: &clock,
                urls: &urls,
            }));
            status = reply.map(|reply| (reply.status, reply.body)).ok();
            Err::<(), _>(ApiError::internal("undo the write for the next iteration"))
        });
        status
    };
    check(name, run(), marker);
    c.bench_function(name, |b| b.iter(run));
}

fn branch_routes(c: &mut Criterion) {
    let w = world();
    let json = "application/vnd.github+json";
    let heads = format!("/repos/alice/public/commits/{}/branches-where-head", w.main);
    let reads = [
        (
            "GET /repos/{owner}/{repo}/branches of 5000, per_page=100",
            (
                "/repos/alice/public/branches",
                "per_page=100",
                json,
                "\"feature-98\"",
            ),
        ),
        (
            "GET /repos/{owner}/{repo}/branches of 5000 under 2 rulesets, protected=false, per_page=100",
            (
                "/repos/alice/public/branches",
                "protected=false&per_page=100",
                json,
                "\"protected\":false",
            ),
        ),
        (
            "GET /repos/{owner}/{repo}/branches of 5000, page 50 of per_page=100",
            (
                "/repos/alice/public/branches",
                "per_page=100&page=50",
                json,
                "\"feature-4998\"",
            ),
        ),
        (
            "GET /repos/{owner}/{repo}/branches of 5000 under 2 rulesets, protected=true, the 1 protected branch",
            (
                "/repos/alice/public/branches",
                "protected=true&per_page=100",
                json,
                "[{\"name\":\"main\"",
            ),
        ),
        (
            "GET /repos/{owner}/{repo}/branches/{branch} of the protected default branch under 2 rulesets",
            (
                "/repos/alice/public/branches/main",
                "",
                json,
                "\"protected\":true",
            ),
        ),
        (
            "GET /repos/{owner}/{repo}/commits/{commit_sha}/branches-where-head of 5000 branches, 52 at the commit",
            (heads.as_str(), "", json, "\"diverged\""),
        ),
    ];
    for (name, request) in reads {
        read_route(c, &w, name, request);
    }
    write_route(
        c,
        &w,
        "POST /repos/{owner}/{repo}/branches/{branch}/rename among 5000 branches",
        (
            Method::POST,
            "/repos/alice/public/branches/feature-1/rename",
            json!({"new_name": "renamed-1"}).to_string(),
            "\"renamed-1\"",
        ),
        (&w.owner, &w.repo),
    );
    for (name, (branch, merge_type)) in [
        (
            "POST /repos/{owner}/{repo}/merge-upstream fast-forward of a tree of 1000 files",
            ("main", "\"fast-forward\""),
        ),
        (
            "POST /repos/{owner}/{repo}/merge-upstream merge of a diverged tree of 1000 files",
            ("diverged", "\"merge\""),
        ),
    ] {
        write_route(
            c,
            &w,
            name,
            (
                Method::POST,
                "/repos/bob/public/merge-upstream",
                json!({"branch": branch}).to_string(),
                merge_type,
            ),
            (&w.fork_owner, &w.fork),
        );
    }
}

fn content_routes(c: &mut Criterion) {
    let w = world();
    let json = "application/vnd.github+json";
    let reads = [
        (
            "GET /repos/{owner}/{repo}/readme of a 20 KiB README",
            ("/repos/alice/public/readme", "", json, "\"README.md\""),
        ),
        (
            "GET /repos/{owner}/{repo}/readme as html of a 20 KiB README",
            (
                "/repos/alice/public/readme",
                "",
                "application/vnd.github.html+json",
                "<article",
            ),
        ),
        (
            "GET /repos/{owner}/{repo}/readme/{dir} of a 4 KiB README",
            (
                "/repos/alice/public/readme/docs",
                "",
                json,
                "\"docs/README.md\"",
            ),
        ),
        (
            "GET /repos/{owner}/{repo}/contents/{path} of a directory of 1000 files, escaping every link",
            (
                "/repos/alice/public/contents/src",
                "",
                json,
                "\"src/file-999.rs\"",
            ),
        ),
    ];
    for (name, request) in reads {
        read_route(c, &w, name, request);
    }
    let sha = blob(&w, "src/file-1.rs");
    let content = STANDARD.encode("pub fn f1() -> usize { 2 }\n".repeat(8));
    write_route(
        c,
        &w,
        "PUT /repos/{owner}/{repo}/contents/{path} update of a file in a tree of 1000 files",
        (
            Method::PUT,
            "/repos/alice/public/contents/src/file-1.rs",
            json!({"message": "update", "content": content, "sha": sha}).to_string(),
            "\"src/file-1.rs\"",
        ),
        (&w.owner, &w.repo),
    );
    write_route(
        c,
        &w,
        "PUT /repos/{owner}/{repo}/contents/{path} creation of a file in a tree of 1000 files",
        (
            Method::PUT,
            "/repos/alice/public/contents/src/new-file.rs",
            json!({"message": "create", "content": content}).to_string(),
            "\"src/new-file.rs\"",
        ),
        (&w.owner, &w.repo),
    );
    write_route(
        c,
        &w,
        "DELETE /repos/{owner}/{repo}/contents/{path} of a file in a tree of 1000 files",
        (
            Method::DELETE,
            "/repos/alice/public/contents/src/file-1.rs",
            json!({"message": "remove", "sha": sha}).to_string(),
            "\"content\":null",
        ),
        (&w.owner, &w.repo),
    );
}

criterion_group!(
    benches,
    file_contents,
    codeowners_rules,
    tag_signatures,
    branch_list_order,
    branch_routes,
    content_routes
);
criterion_main!(benches);
