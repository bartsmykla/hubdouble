use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::hint::black_box;
use std::sync::Arc;

use bytes::Bytes;
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use http::{HeaderMap, Method};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_auth::Actor;
use hubdouble_git::{Git, GitBuilder, ReadJobs};
use hubdouble_model::{
    Account, AccountKind, ApiError, ManualClock, Timestamp, Token, TokenKind, node_id,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query, Registry, Reply};
use hubdouble_store::{Accounts, Store, StoreBuilder};
use serde_json::{Map, Value, json};

const GISTS: usize = 1_000;
const FILES: usize = 10;
const REVISIONS: usize = 1_000;

fn octocat() -> Account {
    Account {
        id: 1,
        node_id: node_id::entity(node_id::USER, 1),
        login: "octocat".into(),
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

fn actor() -> Actor {
    Actor::User {
        user: Arc::new(octocat()),
        token: Arc::new(Token {
            id: 5,
            token: String::new(),
            kind: TokenKind::Personal,
            app_id: None,
            installation_id: None,
            user_id: Some(1),
            repo_ids: None,
            permissions: BTreeMap::new(),
            scopes: vec!["gist".into()],
            expires_at: None,
            revoked: false,
            owner_seeded: false,
            created_at: Timestamp::SEED,
        }),
    }
}

struct World {
    store: Store,
    git: Git,
    rest: Registry,
    clock: Arc<ManualClock>,
    urls: Urls,
    actor: Actor,
}

impl World {
    fn new() -> World {
        let mut builder = StoreBuilder::new();
        let mut git = GitBuilder::new(&mut builder);
        let mut rest = Registry::new();
        hubdouble_api_gists::register(&mut Registrar {
            store: &mut builder,
            rest: &mut rest,
            gql: &mut hubdouble_gql::Registry::new(),
            git: &mut git,
            admin: &mut Admin::new(),
        });
        let clock = Arc::new(ManualClock::new(Timestamp::SEED));
        git.clock(clock.clone());
        let store = builder.build();
        store
            .update(|tx| {
                tx.table_mut::<Accounts>().insert(octocat())?;
                Ok(())
            })
            .unwrap_or_else(|e| panic!("{e}"));
        let urls = store
            .view(|tx| Ok(Urls::new(tx.config(), "")))
            .unwrap_or_else(|e| panic!("{e}"));
        World {
            store,
            git: git.build(),
            rest,
            clock,
            urls,
            actor: actor(),
        }
    }

    fn call(&self, method: &Method, path: &str, query: &str, body: &Bytes) -> Reply {
        let route = self
            .rest
            .route(method, path)
            .unwrap_or_else(|| panic!("{path}"));
        let entry = route.entry.unwrap_or_else(|| panic!("{path}"));
        let headers = HeaderMap::new();
        let query = Query::parse(query);
        let run = |access: Access<'_>| -> Result<Reply, ApiError> {
            let read_jobs = ReadJobs::default();
            let mut ctx = Ctx::new(Parts {
                operation_id: entry.operation_id,
                path,
                params: &route.params,
                query: &query,
                headers: &headers,
                body,
                actor: black_box(&self.actor),
                repo: None,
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
        .unwrap_or_else(|e| panic!("{path}: {e}"))
    }
}

fn create_body(n: usize) -> Bytes {
    let files: Map<String, Value> = (0..FILES)
        .map(|f| {
            let content = (0..50).fold(String::new(), |mut out, l| {
                let _ = writeln!(out, "gist {n} file {f} line {l}");
                out
            });
            (format!("file-{f}.md"), json!({"content": content}))
        })
        .collect();
    Bytes::from(json!({"public": true, "files": files}).to_string())
}

fn bench(c: &mut Criterion) {
    let world = World::new();
    let mut last = String::new();
    for n in 0..GISTS {
        let reply = world.call(&Method::POST, "/gists", "", &create_body(n));
        let created: Value = serde_json::from_slice(&reply.body).unwrap_or_else(|e| panic!("{e}"));
        created["id"]
            .as_str()
            .unwrap_or_default()
            .clone_into(&mut last);
    }
    let empty = Bytes::new();
    let one = format!("/gists/{last}");
    c.bench_function("GET /gists/{gist_id} of 10 files", |b| {
        b.iter(|| world.call(&Method::GET, &one, "", &empty));
    });
    c.bench_function("GET /gists/public of 1000 gists, per_page=100", |b| {
        b.iter(|| world.call(&Method::GET, "/gists/public", "per_page=100", &empty));
    });
    for per_page in ["per_page=1", "per_page=100"] {
        let name = format!("GET /gists of a user with 1000 gists, {per_page}");
        c.bench_function(&name, |b| {
            b.iter(|| world.call(&Method::GET, "/gists", per_page, &empty));
        });
    }
    for n in 0..REVISIONS {
        let change = json!({"files": {"file-0.md": {"content": format!("revision {n}\n")}}});
        world.call(&Method::PATCH, &one, "", &Bytes::from(change.to_string()));
    }
    let commits = format!("{one}/commits");
    let oldest = world.call(&Method::GET, &commits, "per_page=1&page=1001", &empty);
    let oldest: Value = serde_json::from_slice(&oldest.body).unwrap_or_else(|e| panic!("{e}"));
    let oldest = format!(
        "{one}/{}",
        oldest[0]["version"].as_str().unwrap_or_default()
    );
    c.bench_function(
        "GET /gists/{gist_id}/{sha} of the oldest of 1001 revisions",
        |b| {
            b.iter(|| world.call(&Method::GET, &oldest, "", &empty));
        },
    );
    for per_page in ["per_page=1", "per_page=100"] {
        let name = format!("GET /gists/{{gist_id}}/commits of 1001 revisions, {per_page}");
        c.bench_function(&name, |b| {
            b.iter(|| world.call(&Method::GET, &commits, per_page, &empty));
        });
    }
    let snapshot = world.store.snapshot();
    let change = Bytes::from(json!({"files": {"file-1.md": {"content": "changed\n"}}}).to_string());
    c.bench_function("PATCH /gists/{gist_id} of one of 10 files", |b| {
        b.iter_batched(
            || world.store.restore(&snapshot),
            |()| world.call(&Method::PATCH, &one, "", &change),
            BatchSize::PerIteration,
        );
    });
    let body = create_body(GISTS);
    c.bench_function("POST /gists of 10 files", |b| {
        b.iter_batched(
            || world.store.restore(&snapshot),
            |()| world.call(&Method::POST, "/gists", "", &body),
            BatchSize::PerIteration,
        );
    });
}

criterion_group!(benches, bench);
criterion_main!(benches);
