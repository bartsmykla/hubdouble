use std::collections::BTreeMap;
use std::hint::black_box;
use std::sync::Arc;

use bytes::Bytes;
use criterion::{Criterion, criterion_group, criterion_main};
use http::{HeaderMap, Method};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_api_apps::{
    InstallationRequest, InstallationRequests, Manifest, Manifests, PendingChange, Plan, Plans,
    PriceModel, Purchase, Purchases,
};
use hubdouble_auth::Actor;
use hubdouble_git::{Git, GitBuilder, ReadJobs};
use hubdouble_model::{
    Account, AccountKind, ApiError, App, Delivery, DeliveryRequest, DeliveryResponse, Installation,
    ManualClock, Membership, MembershipState, OrgRole, RepositorySelection, Timestamp, Token,
    TokenKind, Webhook, node_id,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query, Registry, Route};
use hubdouble_store::{
    Accounts, Apps, Deliveries, Installations, Memberships, Store, StoreBuilder, TxMut,
};
use serde_json::json;

const OWNER: i64 = 1;
const APP: i64 = 2;
const INSTALL: i64 = 3;
const ALICE: i64 = 5;
const BOB: i64 = 6;
const FREE_PLAN: i64 = 10;
const TRIAL_PLAN: i64 = 11;
const PLANS: i64 = 10;
const ORGS: i64 = 10_000;
const ADMIN_OF: i64 = 100;
const MANY: i64 = 1000;
const CODE: &str = "bench0manifest";
const DAY: i64 = 86_400;

fn account(id: i64, login: &str, kind: AccountKind) -> Account {
    let now = Timestamp::SEED;
    let prefix = if kind == AccountKind::User {
        node_id::USER
    } else {
        node_id::ORGANIZATION
    };
    Account {
        id,
        node_id: node_id::entity(prefix, id),
        login: login.into(),
        kind,
        name: None,
        email: Some(format!("{login}@example.com")),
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
    }
}

fn app(id: i64, slug: &str, bot_id: i64, webhook: Option<Webhook>) -> App {
    let now = Timestamp::SEED;
    App {
        id,
        node_id: node_id::entity(node_id::APP, id),
        slug: slug.into(),
        name: slug.into(),
        owner_id: OWNER,
        bot_id,
        description: None,
        external_url: "https://example.com".into(),
        client_id: format!("{slug}-client"),
        client_secret: format!("{slug}-secret"),
        public_key_pem: String::new(),
        private_key_pem: None,
        webhook,
        permissions: BTreeMap::new(),
        events: vec!["issue_comment".into()],
        device_flow: false,
        created_at: now,
        updated_at: now,
    }
}

fn prepare(store: &Store) -> Result<Actor, ApiError> {
    let now = Timestamp::SEED;
    store.update(|tx| {
        tx.table_mut::<Accounts>()
            .insert(account(OWNER, "example", AccountKind::Organization))?;
        let hook = Webhook {
            url: "http://example.com/webhook".into(),
            secret: Some("hook-secret".into()),
            active: true,
        };
        let app = tx
            .table_mut::<Apps>()
            .insert(app(APP, "demo", 4, Some(hook)))?;
        tx.table_mut::<Installations>().insert(Installation {
            id: INSTALL,
            node_id: node_id::entity(node_id::INSTALLATION, INSTALL),
            app_id: APP,
            account_id: OWNER,
            repository_selection: RepositorySelection::All,
            repo_ids: Vec::new(),
            permissions: BTreeMap::new(),
            events: app.events.clone(),
            suspended_at: None,
            suspended_by: None,
            created_at: now,
            updated_at: now,
        })?;
        let mut deliveries = tx.table_mut::<Deliveries>();
        for id in 1..=1000 {
            deliveries.insert(delivery(id))?;
        }
        Ok(Actor::App { app })
    })
}

fn prepare_market(store: &Store) -> Result<Actor, ApiError> {
    store.update_quiet(|tx| {
        let alice =
            tx.table_mut::<Accounts>()
                .insert(account(ALICE, "alice", AccountKind::User))?;
        tx.table_mut::<Accounts>()
            .insert(account(BOB, "bob", AccountKind::User))?;
        plans(tx)?;
        for i in 0..MANY {
            let org = ORGS + i;
            tx.table_mut::<Accounts>().insert(account(
                org,
                &format!("org-{i:04}"),
                AccountKind::Organization,
            ))?;
            if i < ADMIN_OF {
                tx.table_mut::<Memberships>().insert(Membership {
                    id: 50_000 + i,
                    org_id: org,
                    user_id: ALICE,
                    role: OrgRole::Admin,
                    state: MembershipState::Active,
                })?;
            }
            tx.table_mut::<Purchases>().insert(purchase(i))?;
            tx.table_mut::<InstallationRequests>()
                .insert(InstallationRequest {
                    id: 40_000 + i,
                    app_id: APP,
                    account_id: OWNER,
                    requester_id: ALICE,
                    created_at: Timestamp::SEED.plus_seconds(i),
                    beside: Some(INSTALL),
                    repo_id: None,
                })?;
            tx.table_mut::<Apps>().insert(app(
                70_000 + i,
                &format!("app-{i:04}"),
                80_000 + i,
                None,
            ))?;
        }
        tx.table_mut::<Manifests>().insert(manifest())?;
        Ok(Actor::User {
            token: Arc::new(Token {
                id: 90_000,
                token: "ghu_bench".into(),
                kind: TokenKind::User,
                app_id: Some(APP),
                installation_id: None,
                user_id: Some(ALICE),
                repo_ids: None,
                permissions: BTreeMap::new(),
                scopes: Vec::new(),
                expires_at: None,
                revoked: false,
                owner_seeded: false,
                created_at: Timestamp::SEED,
            }),
            user: alice,
        })
    })
}

fn plans(tx: &mut TxMut<'_>) -> Result<(), ApiError> {
    for n in 0..PLANS {
        let id = FREE_PLAN + n;
        let (price_model, price) = match n {
            0 => (PriceModel::Free, 0),
            n if n % 3 == 2 => (PriceModel::PerUnit, 100 * n),
            n => (PriceModel::FlatRate, 1000 * n),
        };
        tx.table_mut::<Plans>().insert(Plan {
            id,
            app_id: APP,
            number: n + 1,
            name: format!("Plan {n}"),
            description: "A plan of the bench listing".into(),
            monthly_price_in_cents: price,
            yearly_price_in_cents: price * 10,
            price_model,
            has_free_trial: price_model != PriceModel::Free,
            unit_name: (price_model == PriceModel::PerUnit).then(|| "seat".into()),
            state: "published".into(),
            bullets: vec!["Fast".into(), "Kind".into(), "Small".into()],
        })?;
    }
    Ok(())
}

fn purchase(i: i64) -> Purchase {
    let created = Timestamp::SEED.plus_seconds((i * 7919) % MANY);
    let trial = i % 3 == 0;
    let yearly = i % 2 == 1;
    let next = created.plus_seconds(if trial { 14 * DAY } else { 31 * DAY });
    Purchase {
        id: 20_000 + i,
        app_id: APP,
        account_id: ORGS + i,
        plan_id: TRIAL_PLAN,
        billing_cycle: if yearly { "yearly" } else { "monthly" }.into(),
        unit_count: None,
        on_free_trial: trial,
        free_trial_ends_on: trial.then_some(next),
        next_billing_date: Some(next),
        buyer_id: if i % 10 == 0 { ALICE } else { BOB },
        billing_day: 1,
        created_at: created,
        updated_at: created.plus_seconds((i * 1009) % MANY),
        pending: (i % 5 == 0).then(|| PendingChange {
            id: 30_000 + i,
            plan_id: FREE_PLAN,
            unit_count: None,
            billing_cycle: None,
            effective_date: next,
        }),
    }
}

fn manifest() -> Manifest {
    let pem = |label: &str, size: usize| {
        format!(
            "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
            "A".repeat(size)
        )
    };
    Manifest {
        id: 60_000,
        code: CODE.into(),
        owner_id: OWNER,
        name: "Bench Manifest App".into(),
        url: "https://example.com".into(),
        description: Some("Made from a manifest".into()),
        hook: Some(Webhook {
            url: "https://example.com/hook".into(),
            secret: None,
            active: true,
        }),
        events: vec!["issues".into(), "pull_request".into()],
        permissions: BTreeMap::new(),
        created_at: Timestamp::SEED,
        private_key_pem: pem("RSA PRIVATE KEY", 1600),
        public_key_pem: pem("PUBLIC KEY", 390),
    }
}

fn delivery(id: i64) -> Delivery {
    let status_code = if id % 4 == 0 { 503 } else { 200 };
    Delivery {
        id,
        guid: format!("00000000-0000-4000-8000-{id:012x}"),
        app_id: APP,
        hook_id: APP,
        installation_id: Some(INSTALL),
        repo_id: Some(10),
        event: "issue_comment".into(),
        action: Some("created".into()),
        url: "http://example.com/webhook".into(),
        delivered_at: Timestamp::SEED,
        redelivery: false,
        duration: 0.02,
        status: if status_code == 200 {
            "OK"
        } else {
            "Invalid HTTP Response: 503"
        }
        .into(),
        status_code,
        request: DeliveryRequest {
            headers: BTreeMap::new(),
            payload: json!({"action": "created", "comment": {"id": 20, "body": "/agent review"}})
                .to_string()
                .into(),
        },
        response: DeliveryResponse {
            headers: BTreeMap::new(),
            payload: None,
        },
    }
}

struct World {
    store: Store,
    git: Git,
    rest: Registry,
    clock: Arc<ManualClock>,
    urls: Urls,
    headers: HeaderMap,
}

impl World {
    fn new() -> World {
        let mut builder = StoreBuilder::new();
        let mut git = GitBuilder::new(&mut builder);
        let mut rest = Registry::new();
        hubdouble_api_apps::register(&mut Registrar {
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
        let urls = store
            .view(|tx| Ok(Urls::new(tx.config(), "")))
            .unwrap_or_else(|e| panic!("{e}"));
        World {
            store,
            git,
            rest,
            clock,
            urls,
            headers: HeaderMap::new(),
        }
    }

    fn read(&self, c: &mut Criterion, name: &str, actor: &Actor, path: &str, query: &str) {
        let route = self
            .rest
            .route(&Method::GET, path)
            .unwrap_or_else(|| panic!("{path}"));
        let entry = route.entry.unwrap_or_else(|| panic!("{path}"));
        let query = Query::parse(query);
        let body = Bytes::new();
        c.bench_function(name, |b| {
            b.iter(|| {
                self.store
                    .view(|tx| {
                        let read_jobs = ReadJobs::default();
                        let mut ctx = Ctx::new(Parts {
                            operation_id: entry.operation_id,
                            path,
                            params: &route.params,
                            query: &query,
                            headers: &self.headers,
                            body: &body,
                            actor: black_box(actor),
                            repo: None,
                            git: &self.git,
                            read_jobs: &read_jobs,
                            access: Access::Read(tx),
                            clock: self.clock.as_ref(),
                            urls: &self.urls,
                        });
                        (entry.handler)(&mut ctx)
                    })
                    .unwrap_or_else(|e| panic!("{e}"))
            });
        });
    }

    fn route(&self, method: &Method, path: &str) -> Route<'_> {
        self.rest
            .route(method, path)
            .unwrap_or_else(|| panic!("{path}"))
    }

    fn write(
        &self,
        actor: &Actor,
        route: &Route<'_>,
        path: &str,
        body: &Bytes,
        keep: bool,
    ) -> Result<(), ApiError> {
        let entry = route.entry.unwrap_or_else(|| panic!("{path}"));
        let query = Query::default();
        let mut answered = false;
        let result = self.store.update_quiet(|tx| {
            let read_jobs = ReadJobs::default();
            let reply = (entry.handler)(&mut Ctx::new(Parts {
                operation_id: entry.operation_id,
                path,
                params: &route.params,
                query: &query,
                headers: &self.headers,
                body,
                actor: black_box(actor),
                repo: None,
                git: &self.git,
                read_jobs: &read_jobs,
                access: Access::Write(tx.reborrow()),
                clock: self.clock.as_ref(),
                urls: &self.urls,
            }))?;
            black_box(reply);
            answered = true;
            if keep {
                Ok(())
            } else {
                Err(ApiError::internal("rolled back"))
            }
        });
        if answered { Ok(()) } else { result }
    }
}

fn bench(c: &mut Criterion) {
    let world = World::new();
    let app = prepare(&world.store).unwrap_or_else(|e| panic!("{e}"));
    let user = prepare_market(&world.store).unwrap_or_else(|e| panic!("{e}"));

    for (path, query) in [
        ("/app/installations", "per_page=100"),
        ("/app/hook/deliveries", "per_page=100&status=failure"),
        ("/app/hook/deliveries/1000", ""),
    ] {
        world.read(c, path, &app, path, query);
    }

    world.read(c, "GET /app/hook/config", &app, "/app/hook/config", "");
    world.read(
        c,
        "GET /app/installation-requests of 1000, per_page=100",
        &app,
        "/app/installation-requests",
        "per_page=100",
    );
    world.read(
        c,
        "GET /marketplace_listing/plans of 10",
        &app,
        "/marketplace_listing/plans",
        "",
    );
    world.read(
        c,
        "GET /marketplace_listing/plans/{plan_id}/accounts of 1000, per_page=100",
        &app,
        &format!("/marketplace_listing/plans/{TRIAL_PLAN}/accounts"),
        "per_page=100",
    );
    world.read(
        c,
        "GET /marketplace_listing/plans/{plan_id}/accounts of 1000, sort=updated, per_page=100",
        &app,
        &format!("/marketplace_listing/plans/{TRIAL_PLAN}/accounts"),
        "sort=updated&direction=asc&per_page=100",
    );
    world.read(
        c,
        "GET /marketplace_listing/accounts/{account_id} of 1000 purchases",
        &app,
        &format!("/marketplace_listing/accounts/{}", ORGS + 500),
        "",
    );
    world.read(
        c,
        "GET /user/marketplace_purchases of 1000, admin of 100, per_page=100",
        &user,
        "/user/marketplace_purchases",
        "per_page=100",
    );

    let configs = [
        Bytes::from(r#"{"content_type":"form","insecure_ssl":"1"}"#),
        Bytes::from(r#"{"content_type":"json","insecure_ssl":"0"}"#),
    ];
    let mut next = configs.iter().cycle();
    let config = "/app/hook/config";
    let patch = world.route(&Method::PATCH, config);
    c.bench_function("PATCH /app/hook/config with a ping", |b| {
        b.iter(|| {
            let body = next.next().unwrap_or_else(|| panic!("no body"));
            world
                .write(&app, &patch, config, body, true)
                .unwrap_or_else(|e| panic!("{e}"));
        });
    });

    let conversion = format!("/app-manifests/{CODE}/conversions");
    let convert = world.route(&Method::POST, &conversion);
    let none = Bytes::new();
    c.bench_function(
        "POST /app-manifests/{code}/conversions beside 1000 Apps",
        |b| {
            b.iter(|| {
                world
                    .write(&Actor::Anonymous, &convert, &conversion, &none, false)
                    .unwrap_or_else(|e| panic!("{e}"));
            });
        },
    );
}

criterion_group!(benches, bench);
criterion_main!(benches);
