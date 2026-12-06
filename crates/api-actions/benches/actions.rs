use std::collections::BTreeMap;
use std::hint::black_box;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use criterion::{Criterion, criterion_group, criterion_main};
use crypto_box::PublicKey;
use http::{HeaderMap, Method, StatusCode};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_auth::Actor;
use hubdouble_git::{Git, GitBuilder, ReadJobs};
use hubdouble_model::{
    Access as Grant, Account, AccountKind, ApiError, App, Environment, Installation, ManualClock,
    Repo, RepositorySelection, RunStatus, Timestamp, Token, TokenKind, Visibility, WorkflowRun,
    node_id,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Entry, Parts, Query, Registry, Reply, Route};
use hubdouble_store::{
    Accounts, Apps, Environments, Installations, Repos, Store, StoreBuilder, WorkflowRuns,
};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use serde_json::{Value, json};

const PATH: &str = "/repos/demo/project/actions/runs";
const SHA: &str = "0123456789012345678901234567890123456789";

fn account(id: i64, login: &str, kind: AccountKind) -> Account {
    Account {
        id,
        node_id: node_id::entity(node_id::USER, id),
        login: login.into(),
        kind,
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

fn repository(id: i64, owner_id: i64, name: &str) -> Repo {
    let now = Timestamp::SEED;
    Repo {
        id,
        node_id: node_id::entity(node_id::REPOSITORY, id),
        owner_id,
        name: name.into(),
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
        created_at: now,
        updated_at: now,
        pushed_at: None,
    }
}

fn seed(store: &Store) -> Result<Arc<Repo>, ApiError> {
    store.update(|tx| {
        let now = Timestamp::SEED;
        tx.table_mut::<Accounts>()
            .insert(account(1, "demo", AccountKind::User))?;
        let repo = tx.table_mut::<Repos>().insert(Repo {
            id: 2,
            node_id: node_id::entity(node_id::REPOSITORY, 2),
            owner_id: 1,
            name: "project".into(),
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
            created_at: now,
            updated_at: now,
            pushed_at: None,
        })?;
        let mut table = tx.table_mut::<WorkflowRuns>();
        for id in 100..1100 {
            table.insert(WorkflowRun {
                id,
                node_id: node_id::entity(node_id::WORKFLOW_RUN, id),
                repo_id: 2,
                workflow_id: 3,
                name: "CI".into(),
                path: ".github/workflows/ci.yml".into(),
                display_title: "CI".into(),
                run_number: id - 99,
                run_attempt: 1,
                event: "workflow_dispatch".into(),
                status: RunStatus::Queued,
                conclusion: None,
                head_branch: Some(if id % 5 == 0 {
                    "main".into()
                } else {
                    "feature".into()
                }),
                head_sha: SHA.into(),
                head_repo_id: 2,
                actor_id: 1,
                triggering_actor_id: 1,
                check_suite_id: Some(id + 1000),
                pull_request_numbers: Vec::new(),
                inputs: BTreeMap::new(),
                created_at: now,
                updated_at: now,
                run_started_at: None,
            })?;
        }
        Ok(repo)
    })
}

fn run_list(c: &mut Criterion) {
    let mut store = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut store);
    let mut rest = Registry::new();
    hubdouble_api_actions::register(&mut Registrar {
        store: &mut store,
        rest: &mut rest,
        gql: &mut hubdouble_gql::Registry::new(),
        git: &mut git,
        admin: &mut Admin::new(),
    });
    let git = git.build();
    let store = store.build();
    let repo = seed(&store).unwrap_or_else(|e| panic!("{e}"));
    let route = rest
        .route(&Method::GET, PATH)
        .unwrap_or_else(|| panic!("Missing route"));
    let entry = route.entry.unwrap_or_else(|| panic!("Missing handler"));
    let urls = store
        .view(|tx| Ok(Urls::new(tx.config(), "")))
        .unwrap_or_else(|e| panic!("{e}"));
    let query = Query::parse("event=workflow_dispatch&branch=main&status=queued&per_page=30");
    let headers = HeaderMap::new();
    let body = Bytes::new();
    let clock = ManualClock::new(Timestamp::SEED);
    c.bench_function("actions/list 30 filtered runs of 1000", |bench| {
        bench.iter(|| {
            black_box(
                store
                    .view(|tx| {
                        (entry.handler)(&mut Ctx::new(Parts {
                            operation_id: entry.operation_id,
                            path: PATH,
                            params: &route.params,
                            query: &query,
                            headers: &headers,
                            body: &body,
                            actor: &Actor::Anonymous,
                            repo: Some(&repo),
                            git: &git,
                            read_jobs: &ReadJobs::default(),
                            access: Access::Read(tx),
                            clock: &clock,
                            urls: &urls,
                        }))
                    })
                    .unwrap_or_else(|e| panic!("{e}")),
            );
        });
    });
}

const ORG: i64 = 1;
const REPOS: i64 = 1000;
const FIRST_REPO: i64 = 1000;
const ORG_SECRETS: usize = 1000;
const OWNER_SECRETS: usize = 100;
const SELECTED: i64 = 100;
const REPO_PATH: &str = "/repos/acme/r0/actions/secrets";
const ENV_PATH: &str = "/repos/acme/r0/environments/production/secrets";
const ORG_PATH: &str = "/orgs/acme/actions/secrets";

struct World {
    store: Store,
    git: Git,
    rest: Registry,
    actor: Actor,
    repo: Arc<Repo>,
    urls: Urls,
    clock: ManualClock,
}

struct Prepared<'w> {
    method: Method,
    path: String,
    route: Route<'w>,
    entry: &'w Entry,
    query: Query,
    headers: HeaderMap,
    body: Bytes,
}

impl World {
    fn prepare(&self, method: Method, path: &str, query: &str, body: Bytes) -> Prepared<'_> {
        let route = self
            .rest
            .route(&method, path)
            .unwrap_or_else(|| panic!("no route {method} {path}"));
        let entry = route
            .entry
            .unwrap_or_else(|| panic!("no handler {method} {path}"));
        Prepared {
            method,
            path: path.to_owned(),
            route,
            entry,
            query: Query::parse(query),
            headers: HeaderMap::new(),
            body,
        }
    }

    fn run(&self, call: &Prepared<'_>) -> Reply {
        let entry = call.entry;
        let repo = call.path.starts_with("/repos/").then_some(&self.repo);
        let read_jobs = ReadJobs::default();
        macro_rules! run {
            ($access:expr) => {
                (entry.handler)(&mut Ctx::new(Parts {
                    operation_id: entry.operation_id,
                    path: &call.path,
                    params: &call.route.params,
                    query: &call.query,
                    headers: &call.headers,
                    body: &call.body,
                    actor: &self.actor,
                    repo,
                    git: &self.git,
                    read_jobs: &read_jobs,
                    access: $access,
                    clock: &self.clock,
                    urls: &self.urls,
                }))
            };
        }
        let reply = if call.method == Method::GET {
            self.store.view(|tx| run!(Access::Read(tx)))
        } else {
            self.store.update(|tx| run!(Access::Write(tx.reborrow())))
        };
        reply.unwrap_or_else(|e| panic!("{} {}: {e}", call.method, call.path))
    }

    fn call(&self, method: &Method, path: &str, query: &str, body: &Bytes) -> Reply {
        self.run(&self.prepare(method.clone(), path, query, body.clone()))
    }

    fn sealed(&self, list: &str, extra: &Value) -> Bytes {
        let key: Value = serde_json::from_slice(
            &self
                .call(
                    &Method::GET,
                    &format!("{list}/public-key"),
                    "",
                    &Bytes::new(),
                )
                .body,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let bytes: [u8; 32] = STANDARD
            .decode(key["key"].as_str().unwrap_or_default())
            .ok()
            .and_then(|b| b.try_into().ok())
            .unwrap_or_else(|| panic!("no key of {list}"));
        let sealed = PublicKey::from(bytes)
            .seal(&mut StdRng::seed_from_u64(7), &[b'x'; 64])
            .unwrap_or_else(|e| panic!("{e}"));
        let mut body = json!({"encrypted_value": STANDARD.encode(sealed), "key_id": key["key_id"]});
        if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
            body.extend(extra.clone());
        }
        Bytes::from(body.to_string())
    }

    fn put(&self, path: &str, body: &Bytes) -> StatusCode {
        self.call(&Method::PUT, path, "", body).status
    }
}

fn app(permissions: &BTreeMap<String, Grant>) -> App {
    App {
        id: 3,
        node_id: node_id::entity(node_id::APP, 3),
        slug: "secrets".into(),
        name: "Secrets".into(),
        owner_id: ORG,
        bot_id: 4,
        description: None,
        external_url: "https://example.com".into(),
        client_id: "Iv1.secrets".into(),
        client_secret: String::new(),
        public_key_pem: String::new(),
        private_key_pem: None,
        webhook: None,
        permissions: permissions.clone(),
        events: Vec::new(),
        device_flow: false,
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

fn installation(permissions: &BTreeMap<String, Grant>) -> Installation {
    Installation {
        id: 5,
        node_id: node_id::entity(node_id::INSTALLATION, 5),
        app_id: 3,
        account_id: ORG,
        repository_selection: RepositorySelection::All,
        repo_ids: Vec::new(),
        permissions: permissions.clone(),
        events: Vec::new(),
        suspended_at: None,
        suspended_by: None,
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

fn fill(world: &World) {
    let selected: Vec<i64> = (FIRST_REPO..FIRST_REPO + REPOS).collect();
    let few: Vec<i64> = (FIRST_REPO..FIRST_REPO + 10).collect();
    let all = json!({"visibility": "all"});
    let some = json!({"visibility": "selected", "selected_repository_ids": few});
    for (list, count, extra) in [
        (REPO_PATH, OWNER_SECRETS, json!({})),
        (ENV_PATH, OWNER_SECRETS, json!({})),
        (ORG_PATH, ORG_SECRETS - 1, all),
    ] {
        let body = world.sealed(list, &extra);
        let selecting = world.sealed(list, &some);
        for i in 0..count {
            let body = if list == ORG_PATH && i % 4 == 0 {
                &selecting
            } else {
                &body
            };
            assert_eq!(
                world.put(&format!("{list}/S{i:04}"), body),
                StatusCode::CREATED
            );
        }
    }
    let shared = world.sealed(
        ORG_PATH,
        &json!({"visibility": "selected", "selected_repository_ids": selected}),
    );
    assert_eq!(
        world.put(&format!("{ORG_PATH}/SHARED"), &shared),
        StatusCode::CREATED
    );
}

fn secrets_world() -> World {
    let mut store = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut store);
    let mut rest = Registry::new();
    hubdouble_api_actions::register(&mut Registrar {
        store: &mut store,
        rest: &mut rest,
        gql: &mut hubdouble_gql::Registry::new(),
        git: &mut git,
        admin: &mut Admin::new(),
    });
    let git = git.build();
    let store = store.build();
    let permissions = BTreeMap::from([
        ("secrets".to_owned(), Grant::Write),
        ("environments".to_owned(), Grant::Write),
        ("organization_secrets".to_owned(), Grant::Write),
    ]);
    let (actor, repo, urls) = store
        .update_quiet(|tx| {
            tx.table_mut::<Accounts>()
                .insert(account(ORG, "acme", AccountKind::Organization))?;
            let bot =
                tx.table_mut::<Accounts>()
                    .insert(account(4, "secrets[bot]", AccountKind::Bot))?;
            let app = tx.table_mut::<Apps>().insert(app(&permissions))?;
            let installation = tx
                .table_mut::<Installations>()
                .insert(installation(&permissions))?;
            let mut first = None;
            for i in 0..REPOS {
                let repo = tx.table_mut::<Repos>().insert(repository(
                    FIRST_REPO + i,
                    ORG,
                    &format!("r{i}"),
                ))?;
                first.get_or_insert(repo);
            }
            tx.table_mut::<Environments>().insert(Environment {
                id: 10,
                node_id: node_id::entity(node_id::ENVIRONMENT, 10),
                repo_id: FIRST_REPO,
                name: "production".into(),
                created_at: Timestamp::SEED,
                updated_at: Timestamp::SEED,
            })?;
            let actor = Actor::Installation {
                token: Arc::new(Token {
                    id: 6,
                    token: String::new(),
                    kind: TokenKind::Installation,
                    app_id: Some(app.id),
                    installation_id: Some(installation.id),
                    user_id: None,
                    repo_ids: None,
                    permissions: BTreeMap::new(),
                    scopes: Vec::new(),
                    expires_at: None,
                    revoked: false,
                    owner_seeded: false,
                    created_at: Timestamp::SEED,
                }),
                installation,
                app,
                bot,
            };
            let repo = first.ok_or_else(ApiError::not_found)?;
            Ok((actor, repo, Urls::new(tx.config(), "")))
        })
        .unwrap_or_else(|e| panic!("seed the benchmark: {e}"));
    let world = World {
        store,
        git,
        rest,
        actor,
        repo,
        urls,
        clock: ManualClock::new(Timestamp::SEED),
    };
    fill(&world);
    world
}

fn secrets(c: &mut Criterion) {
    let world = secrets_world();
    for (name, path, query, total) in [
        (
            "actions/list-repo-secrets 100 of 100",
            REPO_PATH,
            "per_page=100",
            Some(100),
        ),
        (
            "actions/list-environment-secrets 100 of 100",
            ENV_PATH,
            "per_page=100",
            Some(100),
        ),
        (
            "actions/list-org-secrets 100 of 1000",
            ORG_PATH,
            "per_page=100",
            Some(1000),
        ),
        (
            "actions/list-selected-repos-for-org-secret 100 of 1000",
            "/orgs/acme/actions/secrets/SHARED/repositories",
            "per_page=100",
            Some(1000),
        ),
        (
            "actions/get-repo-public-key",
            "/repos/acme/r0/actions/secrets/public-key",
            "",
            None,
        ),
        (
            "actions/get-environment-public-key",
            "/repos/acme/r0/environments/production/secrets/public-key",
            "",
            None,
        ),
        (
            "actions/get-org-public-key",
            "/orgs/acme/actions/secrets/public-key",
            "",
            None,
        ),
        (
            "actions/list-repo-organization-secrets 100 of 1000",
            "/repos/acme/r0/actions/organization-secrets",
            "per_page=100",
            Some(1000),
        ),
    ] {
        let call = world.prepare(Method::GET, path, query, Bytes::new());
        let reply = world.run(&call);
        assert_eq!(reply.status, StatusCode::OK, "{name}");
        if let Some(total) = total {
            let body: Value = serde_json::from_slice(&reply.body).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(body["total_count"], total, "{name}");
        }
        c.bench_function(name, |b| {
            b.iter(|| black_box(world.run(&call)));
        });
    }
    let repo_write = world.sealed(REPO_PATH, &json!({}));
    let ids: Vec<i64> = (FIRST_REPO..FIRST_REPO + SELECTED).collect();
    let org_write = world.sealed(
        ORG_PATH,
        &json!({"visibility": "selected", "selected_repository_ids": ids}),
    );
    for (name, path, body) in [
        (
            "actions/create-or-update-repo-secret, update of 100",
            format!("{REPO_PATH}/S0000"),
            repo_write,
        ),
        (
            "actions/create-or-update-org-secret, 100 repos, of 1000",
            format!("{ORG_PATH}/SHARED"),
            org_write,
        ),
    ] {
        let call = world.prepare(Method::PUT, &path, "", body);
        assert_eq!(world.run(&call).status, StatusCode::NO_CONTENT);
        c.bench_function(name, |b| {
            b.iter(|| black_box(world.run(&call)));
        });
    }
}

criterion_group!(benches, run_list, secrets);
criterion_main!(benches);
