use std::collections::HashMap;
use std::future::poll_fn;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::Poll;
use std::thread::ThreadId;
use std::time::Duration;

use bytes::Bytes;
use http::{Method, Request};
use http_body_util::Full;
use hubdouble_ext::{ExtLogSink, ExtensionInfo, GitHubCatalog, GitHubRepoRef, MountedExtension};
use hubdouble_git::{Git, GitBuilder};
use hubdouble_model::{ApiError, Clock, Config};
use hubdouble_rest::Params;
use hubdouble_store::{Accounts, Repos, Snapshot, Store, StoreBuilder, Tx, TxMut};
use hyper::body::Incoming;
use parking_lot::{Mutex, RwLock};

use crate::faults::Faults;
use crate::log::Log;
use crate::{events, kinds, reads, seed};

/// What a seed kind applies with: the transaction, git, the clock and the environment lookup.
pub struct SeedCtx<'a> {
    pub tx: TxMut<'a>,
    pub git: &'a Git,
    pub clock: &'a dyn Clock,
    pub env: &'a dyn Fn(&str) -> Option<String>,
}

/// Applies one seed object of a kind; also serves `POST /_hubdouble/{kind}`.
pub type KindApply = fn(&mut SeedCtx<'_>, serde_json::Value) -> Result<(), ApiError>;

/// Built by the server after the registries freeze.
pub struct Services {
    pub store: Store,
    pub git: Git,
    pub hooks: hubdouble_hooks::Handle,
    pub clock: Arc<dyn Clock>,
    pub config: Arc<Config>,
}

pub struct AdminRequest {
    pub request: Request<Incoming>,
    pub params: Params,
    pub services: Arc<Services>,
}

pub type AdminResponse = hyper::Response<Full<Bytes>>;
pub type AdminHandler =
    Arc<dyn Fn(AdminRequest) -> Pin<Box<dyn Future<Output = AdminResponse> + Send>> + Send + Sync>;

/// One line of the request log the server writes for every API request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogEntry<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub operation_id: &'a str,
    pub actor: Option<&'a str>,
    pub status: u16,
}

/// What the server asks the fault list about before it runs a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FaultQuery<'a> {
    pub method: &'a str,
    pub path: &'a str,
    /// The REST operation ID, or the GraphQL operation name.
    pub operation: &'a str,
}

/// An injected answer that replaces the real one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub status: u16,
    pub body: Bytes,
    pub headers: Vec<(String, String)>,
    pub delay: Duration,
}

/// The admin API: seed kinds in registration order, extra admin routes, faults and the request log.
#[derive(Default)]
pub struct Admin {
    pub(crate) kinds: Vec<(&'static str, KindApply)>,
    pub(crate) routes: Vec<(Method, String, AdminHandler)>,
    pub(crate) snapshot: Mutex<Option<Arc<Snapshot>>>,
    pub(crate) log: Arc<Log>,
    pub(crate) faults: Faults,
    pub(crate) compiled_extensions: Vec<ExtensionInfo>,
    pub(crate) extensions: Vec<Arc<MountedExtension>>,
    pub(crate) catalog_override: TxCatalogOverride,
    pub(crate) seed_lock: Mutex<()>,
}

/// Same-thread transaction-scoped override for `StoreGitHubCatalog`, preventing self-deadlock if
/// an extension queries its factory-supplied [`GitHubCatalog`] while GitHub's store write lock is
/// held during seeding or unified reset.
#[derive(Clone, Default)]
pub struct TxCatalogOverride {
    active: Arc<RwLock<HashMap<ThreadId, Arc<dyn GitHubCatalog>>>>,
}

impl TxCatalogOverride {
    /// Returns the active transaction catalog when called on the thread that installed it.
    #[must_use]
    pub fn current(&self) -> Option<Arc<dyn GitHubCatalog>> {
        self.active
            .read()
            .get(&std::thread::current().id())
            .cloned()
    }

    pub(crate) fn enter(&self, catalog: Arc<dyn GitHubCatalog>) -> TxCatalogGuard<'_> {
        let tid = std::thread::current().id();
        let prev = self.active.write().insert(tid, catalog);
        TxCatalogGuard {
            active: &self.active,
            tid,
            prev,
        }
    }
}

pub(crate) struct TxCatalogGuard<'a> {
    active: &'a RwLock<HashMap<ThreadId, Arc<dyn GitHubCatalog>>>,
    tid: ThreadId,
    prev: Option<Arc<dyn GitHubCatalog>>,
}

impl Drop for TxCatalogGuard<'_> {
    fn drop(&mut self) {
        let mut map = self.active.write();
        match self.prev.take() {
            Some(prev) => {
                map.insert(self.tid, prev);
            }
            None => {
                map.remove(&self.tid);
            }
        }
    }
}

impl Admin {
    #[must_use]
    pub fn new() -> Admin {
        Admin::default()
    }

    /// A seed kind and `POST /_hubdouble/{name}`; kinds apply in registration order.
    pub fn kind(&mut self, name: &'static str, apply: KindApply) {
        self.kinds.push((name, apply));
    }

    /// An extra admin route under `/_hubdouble/`.
    pub fn route(&mut self, method: Method, path: &str, h: AdminHandler) {
        self.routes.push((method, path.to_owned(), h));
    }

    /// The registered kind names, in application order.
    pub fn kind_names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.kinds.iter().map(|(n, _)| *n)
    }

    /// Answers a request under `/_hubdouble/`. Every route needs `Authorization: Bearer <admin
    /// token>`; without it the answer is `401`. A route that panics answers `500`, and its store
    /// update rolls back.
    pub async fn serve(
        &self,
        request: Request<Incoming>,
        services: Arc<Services>,
    ) -> AdminResponse {
        let mut answer = pin!(self.dispatch(request, services));
        poll_fn(|cx| {
            catch_unwind(AssertUnwindSafe(|| answer.as_mut().poll(cx))).unwrap_or_else(|_| {
                Poll::Ready(crate::error_response(&ApiError::internal(
                    "Internal Server Error",
                )))
            })
        })
        .await
    }

    /// Attaches compiled extension metadata and enabled mounted extensions before serving.
    pub fn mount_extensions(
        &mut self,
        compiled: Vec<ExtensionInfo>,
        mounted: Vec<Arc<MountedExtension>>,
    ) {
        self.compiled_extensions = compiled;
        self.extensions = mounted;
    }

    /// Returns a log sink that forwards extension requests into the unified `/_hubdouble/log`.
    #[must_use]
    pub fn extension_log_sink(&self) -> ExtLogSink {
        let log = self.log.clone();
        Arc::new(move |entry| log.record_extension(entry))
    }

    /// Returns the shared transaction-catalog override handle for `StoreGitHubCatalog`.
    #[must_use]
    pub fn catalog_override(&self) -> TxCatalogOverride {
        self.catalog_override.clone()
    }

    /// Applies `HUBDOUBLE_SEED` with [`Store::update_quiet`] and takes the reset snapshot, then
    /// loads each enabled extension's seed entries and optional per-extension seed file. A seed
    /// that fails changes nothing.
    ///
    /// # Errors
    ///
    /// An error naming the entry's position when an entry fails, and `500` when applying the
    /// seed panics, for example when it runs out of IDs.
    pub fn load_seed(
        &self,
        services: &Services,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<(), ApiError> {
        let values = match &services.config.seed {
            Some(path) => {
                let text = std::fs::read_to_string(path).map_err(|e| {
                    ApiError::unprocessable(format!("seed {}: {e}", path.display()))
                })?;
                seed::parse(path, &text)?
            }
            None => Vec::new(),
        };
        let base = services.config.seed.as_deref().and_then(Path::parent);
        let mut prepared = seed::prepare_with_extensions(
            values,
            &self.kinds,
            &self.extensions,
            &self.compiled_extensions,
            env,
            base,
        )?;
        let mut prepared_extensions = Vec::with_capacity(self.extensions.len());
        for ext in &self.extensions {
            let entries = prepared.extensions.remove(ext.name()).unwrap_or_default();
            let ready = ext
                .prepare_seed(entries, env)
                .map_err(hubdouble_ext::ExtError::into_api_error)?;
            prepared_extensions.push((ext, ready));
        }
        let ctx = seed::Env {
            git: &services.git,
            clock: &services.clock,
            lookup: env,
        };
        let _seed_guard = self.seed_lock.lock();
        let loaded = catch_unwind(AssertUnwindSafe(|| {
            services.store.update_quiet(|tx| {
                seed::apply(tx, prepared.github, &ctx)?;
                if prepared_extensions.is_empty() {
                    return Ok(Vec::new());
                }
                let catalog: Arc<dyn GitHubCatalog> = Arc::new(SeedGitHubCatalog::from_tx(tx));
                let _tx_catalog = self.catalog_override.enter(Arc::clone(&catalog));
                let mut guard = RollbackLoaded {
                    loaded: Vec::with_capacity(prepared_extensions.len()),
                    armed: true,
                };
                for (ext, entries) in prepared_extensions {
                    ext.apply_prepared_seed(entries, env, catalog.as_ref())
                        .map_err(hubdouble_ext::ExtError::into_api_error)?;
                    guard.loaded.push(ext);
                }
                guard.armed = false;
                Ok(std::mem::take(&mut guard.loaded))
            })
        }))
        .unwrap_or_else(|_| Err(ApiError::internal("Applying the seed panicked")))?;
        let mut commit_panicked = false;
        for ext in &loaded {
            if catch_unwind(AssertUnwindSafe(|| ext.commit_seed())).is_err() {
                commit_panicked = true;
            }
        }
        if commit_panicked {
            return Err(ApiError::internal("Finalizing the extension seed panicked"));
        }
        *self.snapshot.lock() = Some(Arc::new(services.store.snapshot()));
        Ok(())
    }

    /// The request log hook: the server calls it once per API request.
    pub fn record(&self, entry: &LogEntry<'_>) {
        self.log.record(entry);
    }

    /// The delivery runtime's observer: it puts each event and each logged delivery in the
    /// request log.
    #[must_use]
    pub fn observer(&self) -> hubdouble_hooks::Observer {
        let log = self.log.clone();
        Arc::new(move |notice| log.note(notice))
    }

    /// The faults hook: the server calls it before it runs a request. A fault with a `count`
    /// answers that many requests.
    #[must_use]
    pub fn fault(&self, query: &FaultQuery<'_>) -> Option<Fault> {
        self.faults.take(query)
    }
}

struct RollbackLoaded<'a> {
    loaded: Vec<&'a Arc<MountedExtension>>,
    armed: bool,
}

impl Drop for RollbackLoaded<'_> {
    fn drop(&mut self) {
        if self.armed {
            for done in self.loaded.iter().rev() {
                done.rollback_seed();
            }
        }
    }
}

pub(crate) struct SeedGitHubCatalog {
    repos: Vec<GitHubRepoRef>,
    by_full_name: HashMap<(String, String), usize>,
    by_id: HashMap<i64, usize>,
    base_url: String,
    web_url: String,
}

impl SeedGitHubCatalog {
    pub(crate) fn from_tx(tx: &Tx) -> SeedGitHubCatalog {
        let accounts = tx.table::<Accounts>();
        let web_url = tx.config().web_url.clone();
        let base_url = tx.config().base_url.clone();
        let mut repos = Vec::new();
        let mut by_full_name = HashMap::new();
        let mut by_id = HashMap::new();
        for repo in tx.table::<Repos>().iter() {
            let owner = accounts.author(repo.owner_id);
            let full_name = format!("{}/{}", owner.login, repo.name);
            let idx = repos.len();
            by_full_name.insert(
                (
                    owner.login.to_ascii_lowercase(),
                    repo.name.to_ascii_lowercase(),
                ),
                idx,
            );
            by_id.insert(repo.id, idx);
            repos.push(GitHubRepoRef {
                id: repo.id,
                owner: owner.login.clone(),
                name: repo.name.clone(),
                web_url: format!("{web_url}/{full_name}"),
                full_name,
                default_branch: repo.default_branch.clone(),
                private: repo.is_private(),
            });
        }
        SeedGitHubCatalog {
            repos,
            by_full_name,
            by_id,
            base_url,
            web_url,
        }
    }
}

impl GitHubCatalog for SeedGitHubCatalog {
    fn repo_by_full_name(&self, owner: &str, name: &str) -> Option<GitHubRepoRef> {
        let idx = *self
            .by_full_name
            .get(&(owner.to_ascii_lowercase(), name.to_ascii_lowercase()))?;
        self.repos.get(idx).cloned()
    }

    fn repo_by_id(&self, id: i64) -> Option<GitHubRepoRef> {
        let idx = *self.by_id.get(&id)?;
        self.repos.get(idx).cloned()
    }

    fn repos(&self) -> Vec<GitHubRepoRef> {
        self.repos.clone()
    }

    fn github_base_url(&self) -> &str {
        &self.base_url
    }

    fn github_web_url(&self) -> &str {
        &self.web_url
    }
}

/// Registers the core kinds (users, orgs, repositories, Apps, installations, tokens) and admin
/// routes; `hubdouble-api::register_all` calls it before every API crate.
pub fn register(r: &mut Registrar<'_>) {
    r.store
        .register_table::<crate::properties::RepositoryProperties>()
        .on_delete(crate::properties::forget);
    r.admin.kind("user", kinds::user_kind);
    r.admin.kind("org", kinds::org_kind);
    r.admin.kind("repository", kinds::repository_kind);
    r.admin.kind("app", kinds::app_kind);
    r.admin.kind("installation", kinds::installation_kind);
    r.admin.kind("token", kinds::token_kind);
    r.admin
        .route(Method::GET, "/user/{login}", reads::user_route());
    r.admin
        .route(Method::GET, "/app/{slug}", reads::app_route());
    r.admin.route(Method::POST, "/events", events::route());
}

/// Handed to each track crate's `pub fn register(r: &mut Registrar)`.
pub struct Registrar<'a> {
    pub store: &'a mut StoreBuilder,
    pub rest: &'a mut hubdouble_rest::Registry,
    pub gql: &'a mut hubdouble_gql::Registry,
    pub git: &'a mut GitBuilder,
    pub admin: &'a mut Admin,
}
