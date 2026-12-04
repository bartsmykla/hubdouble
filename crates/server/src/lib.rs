//! The HTTP edge: environment parsing, listeners, the request pipeline, the error writer,
//! conditional requests, faults, `/_blobs`, mounted extensions and graceful shutdown.

mod blobs;
mod catalog;
mod config;
mod pipeline;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use hubdouble_admin::{Admin, Registrar, Services};
use hubdouble_ext::{
    ExtError, ExtInit, ExtensionFactory, GitHubCatalog, MountedExtension, ResolvedExtension,
};
use hubdouble_git::GitBuilder;
use hubdouble_model::{ApiError, Clock, Config};
use hubdouble_store::StoreBuilder;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use hyper_util::server::graceful::GracefulShutdown;
use parking_lot::Mutex;
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};
use tokio::task::{AbortHandle, JoinSet};

pub use config::{ConfigError, config_from_env};

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("bind {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        source: std::io::Error,
    },
    #[error("start the webhook workers: {0}")]
    Hooks(#[from] hubdouble_hooks::HooksError),
    #[error("load the seed: {0}")]
    Seed(ApiError),
    #[error("extension error: {0}")]
    Extension(#[from] ExtError),
}

/// Every registry, still open: `register` (normally `hubdouble_api::register_all`) fills them.
pub struct Registries {
    pub store: StoreBuilder,
    pub rest: hubdouble_rest::Registry,
    pub gql: hubdouble_gql::Registry,
    pub git: GitBuilder,
    pub admin: Admin,
}

impl Registries {
    #[must_use]
    pub fn new(register: fn(&mut Registrar<'_>)) -> Registries {
        let mut store = StoreBuilder::new();
        let git = GitBuilder::new(&mut store);
        hubdouble_auth::register_tables(&mut store);
        let mut r = Registries {
            store,
            rest: hubdouble_rest::Registry::new(),
            gql: hubdouble_gql::Registry::new(),
            git,
            admin: Admin::new(),
        };
        register(&mut Registrar {
            store: &mut r.store,
            rest: &mut r.rest,
            gql: &mut r.gql,
            git: &mut r.git,
            admin: &mut r.admin,
        });
        r
    }
}

/// Bound TCP listeners for the GitHub server and every enabled extension.
pub struct BoundListeners {
    pub github: TcpListener,
    pub extensions: Vec<(&'static str, TcpListener)>,
}

/// A started server: the registries are frozen, webhook workers run, and enabled extensions are
/// mounted.
struct AbortHooksOnDrop<'a> {
    hooks: &'a hubdouble_hooks::Handle,
    armed: bool,
}

impl Drop for AbortHooksOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.hooks.abort();
        }
    }
}

#[derive(Clone)]
pub struct Server {
    inner: Arc<pipeline::Inner>,
}

impl Server {
    /// Freezes the registries, starts the webhook workers and applies `config.seed` when set.
    /// Call it inside a tokio runtime.
    ///
    /// # Errors
    ///
    /// [`ServerError`] when the workers cannot start or the seed does not apply.
    pub fn start(
        config: Config,
        clock: Arc<dyn Clock>,
        env: &dyn Fn(&str) -> Option<String>,
        registries: Registries,
    ) -> Result<Server, ServerError> {
        Server::start_with_extensions(config, clock, env, registries, &[], Vec::new())
    }

    /// Freezes the registries, mounts enabled extensions, starts the webhook workers and loads
    /// `config.seed` together with any per-extension seed files. Call it inside a tokio runtime.
    ///
    /// # Errors
    ///
    /// [`ServerError`] when webhook workers cannot start, an extension fails initialization, or
    /// seed loading fails.
    pub fn start_with_extensions(
        config: Config,
        clock: Arc<dyn Clock>,
        env: &dyn Fn(&str) -> Option<String>,
        registries: Registries,
        compiled: &[Arc<dyn ExtensionFactory>],
        resolved: Vec<ResolvedExtension>,
    ) -> Result<Server, ServerError> {
        let Registries {
            mut store,
            rest,
            gql,
            mut git,
            mut admin,
        } = registries;
        git.clock(clock.clone());
        let config = Arc::new(config);
        store.clock(clock.clone());
        let store = store.build_with(config.clone());
        let hooks = hubdouble_hooks::Handle::start_with(
            store.clone(),
            clock.clone(),
            hubdouble_hooks::Options {
                observer: Some(admin.observer()),
                timeout: config.webhook_timeout,
                ..hubdouble_hooks::Options::default()
            },
        )?;
        let services = Arc::new(Services {
            store,
            git: git.build(),
            hooks,
            clock,
            config,
        });
        let mut startup_guard = AbortHooksOnDrop {
            hooks: &services.hooks,
            armed: true,
        };
        let mut mounted = Vec::with_capacity(resolved.len());
        if !resolved.is_empty() {
            let github_catalog: Arc<dyn GitHubCatalog> =
                Arc::new(catalog::StoreGitHubCatalog::new(
                    services.store.clone(),
                    services.config.clone(),
                    admin.catalog_override(),
                ));
            let sink = admin.extension_log_sink();
            for ResolvedExtension {
                factory,
                config: ext_config,
            } in resolved
            {
                let ext = factory.build(ExtInit {
                    config: ext_config.clone(),
                    clock: services.clock.clone(),
                    env,
                    github: Arc::clone(&github_catalog),
                })?;
                mounted.push(Arc::new(MountedExtension::new(
                    ext,
                    ext_config,
                    services.clock.clone(),
                    Arc::clone(&github_catalog),
                    Some(Arc::clone(&sink)),
                )));
            }
        }
        let compiled_infos = compiled.iter().map(|f| f.info()).collect();
        admin.mount_extensions(compiled_infos, mounted.clone());
        if services.config.seed.is_some() || !mounted.is_empty() {
            admin.load_seed(&services, env).map_err(ServerError::Seed)?;
        }
        startup_guard.armed = false;
        drop(startup_guard);
        Ok(Server {
            inner: Arc::new(pipeline::Inner::new(services, rest, gql, admin, mounted)),
        })
    }

    #[must_use]
    pub fn services(&self) -> &Arc<Services> {
        &self.inner.services
    }

    #[must_use]
    pub fn extensions(&self) -> &[Arc<MountedExtension>] {
        &self.inner.extensions
    }

    /// Binds `config.addr`; bind before [`Server::serve`] so the port is known and taken early.
    ///
    /// # Errors
    ///
    /// [`ServerError::Bind`] when the address is not free.
    pub async fn bind(&self) -> Result<TcpListener, ServerError> {
        let addr = self.inner.services.config.addr;
        TcpListener::bind(addr)
            .await
            .map_err(|source| ServerError::Bind { addr, source })
    }

    /// Binds the GitHub listener and every enabled extension's TCP listener before serving.
    ///
    /// # Errors
    ///
    /// [`ServerError::Bind`] naming the first address that could not be bound.
    pub async fn bind_all(&self) -> Result<BoundListeners, ServerError> {
        let github = self.bind().await?;
        let mut extensions = Vec::with_capacity(self.inner.extensions.len());
        for ext in self.inner.extensions.iter() {
            let addr = ext.config().addr;
            let listener = TcpListener::bind(addr)
                .await
                .map_err(|source| ServerError::Bind { addr, source })?;
            extensions.push((ext.name(), listener));
        }
        Ok(BoundListeners { github, extensions })
    }

    /// Serves HTTP/1.1 and h2c on the GitHub `listener` only until `shutdown` completes, then lets
    /// open connections finish for at most `config.shutdown_grace` and stops the webhook workers.
    /// When extensions are mounted via [`Server::start_with_extensions`], use [`Server::bind_all`]
    /// and [`Server::serve_all`] instead.
    pub async fn serve(&self, listener: TcpListener, shutdown: impl Future<Output = ()>) {
        self.serve_all(
            BoundListeners {
                github: listener,
                extensions: Vec::new(),
            },
            shutdown,
        )
        .await;
    }

    /// Serves the GitHub listener and all mounted extension listeners concurrently until `shutdown`
    /// completes. When extension listeners are bound, open connections and HTTP/2 streams across
    /// every listener share one `config.shutdown_grace` deadline and any leftover tasks are
    /// cancelled and joined before stopping webhook workers and running extension shutdown hooks.
    /// When no extension listeners are bound, uses the lightweight [`Server::serve`] path.
    pub async fn serve_all(&self, listeners: BoundListeners, shutdown: impl Future<Output = ()>) {
        if listeners.extensions.is_empty() {
            self.serve_github_only(listeners.github, shutdown).await;
            return;
        }
        let grace = self.inner.services.config.shutdown_grace;
        let (stop_tx, rx) = watch::channel(None::<tokio::time::Instant>);
        let mut ext_tasks = JoinSet::new();
        for (name, ext_listener) in listeners.extensions {
            if let Some(ext) = self
                .inner
                .extensions
                .iter()
                .find(|e| e.name() == name)
                .cloned()
            {
                let ext_rx = rx.clone();
                ext_tasks.spawn(async move {
                    serve_extension_listener(ext, ext_listener, ext_rx, grace).await;
                });
            }
        }

        let graceful = GracefulShutdown::new();
        let github_tasks = TaskGroup::default();
        let builder = auto::Builder::new(github_tasks.clone());
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                accepted = listeners.github.accept() => {
                    let Ok((stream, peer)) = accepted else { continue };
                    let inner = self.inner.clone();
                    let service = hyper::service::service_fn(move |req| {
                        let inner = inner.clone();
                        async move { Ok::<_, Infallible>(inner.handle(req, peer.ip()).await) }
                    });
                    let conn = graceful.watch(builder.serve_connection(TokioIo::new(stream), service).into_owned());
                    github_tasks.spawn(async move {
                        let _ = conn.await;
                    });
                }
                () = &mut shutdown => break,
            }
        }
        drop(listeners.github);
        let deadline = tokio::time::Instant::now() + grace;
        let _ = stop_tx.send(Some(deadline));
        drain_listener(graceful, &github_tasks, deadline).await;
        while ext_tasks.join_next().await.is_some() {}
        self.inner.services.hooks.shutdown().await;
        for ext in self.inner.extensions.iter() {
            ext.shutdown().await;
        }
    }

    async fn serve_github_only(&self, listener: TcpListener, shutdown: impl Future<Output = ()>) {
        let graceful = GracefulShutdown::new();
        let builder = auto::Builder::new(TokioExecutor::new());
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, peer)) = accepted else { continue };
                    let inner = self.inner.clone();
                    let service = hyper::service::service_fn(move |req| {
                        let inner = inner.clone();
                        async move { Ok::<_, Infallible>(inner.handle(req, peer.ip()).await) }
                    });
                    let conn = graceful.watch(builder.serve_connection(TokioIo::new(stream), service).into_owned());
                    tokio::spawn(async move {
                        let _ = conn.await;
                    });
                }
                () = &mut shutdown => break,
            }
        }
        drop(listener);
        let grace = self.inner.services.config.shutdown_grace;
        tokio::select! {
            () = graceful.shutdown() => {}
            () = tokio::time::sleep(grace) => {}
        }
        self.inner.services.hooks.shutdown().await;
        for ext in self.inner.extensions.iter() {
            ext.shutdown().await;
        }
    }
}

#[derive(Clone, Default)]
struct TaskGroup {
    inner: Arc<TaskGroupInner>,
}

#[derive(Default)]
struct TaskGroupInner {
    state: Mutex<TaskGroupState>,
    empty: Notify,
}

#[derive(Default)]
struct TaskGroupState {
    tasks: HashMap<u64, Option<AbortHandle>>,
    next_id: u64,
    closed: bool,
}

struct TaskDropGuard {
    inner: Arc<TaskGroupInner>,
    id: u64,
}

impl Drop for TaskDropGuard {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock();
        state.tasks.remove(&self.id);
        if state.tasks.is_empty() {
            self.inner.empty.notify_waiters();
        }
    }
}

struct GuardedFuture<F> {
    fut: Pin<Box<F>>,
    _guard: TaskDropGuard,
}

impl<F: Future<Output = ()>> Future for GuardedFuture<F> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.fut.as_mut().poll(cx)
    }
}

impl TaskGroup {
    fn spawn<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let id = {
            let mut state = self.inner.state.lock();
            if state.closed {
                drop(state);
                drop(fut);
                return;
            }
            let id = state.next_id;
            state.next_id = state.next_id.wrapping_add(1);
            state.tasks.insert(id, None);
            id
        };
        let guarded = GuardedFuture {
            fut: Box::pin(fut),
            _guard: TaskDropGuard {
                inner: Arc::clone(&self.inner),
                id,
            },
        };
        let handle = tokio::spawn(guarded);
        let abort = {
            let mut state = self.inner.state.lock();
            if state.closed {
                true
            } else {
                if let Some(slot) = state.tasks.get_mut(&id) {
                    *slot = Some(handle.abort_handle());
                }
                false
            }
        };
        if abort {
            handle.abort();
        }
    }

    fn close_and_abort_all(&self) {
        let handles: Vec<AbortHandle> = {
            let mut state = self.inner.state.lock();
            state.closed = true;
            state.tasks.values().flatten().cloned().collect()
        };
        for handle in handles {
            handle.abort();
        }
    }

    async fn wait_empty(&self) {
        loop {
            let notified = self.inner.empty.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.state.lock().tasks.is_empty() {
                return;
            }
            notified.await;
        }
    }
}

impl<F> hyper::rt::Executor<F> for TaskGroup
where
    F: Future + Send + 'static,
{
    fn execute(&self, fut: F) {
        self.spawn(async move {
            let _ = fut.await;
        });
    }
}

async fn drain_listener(
    graceful: GracefulShutdown,
    tasks: &TaskGroup,
    deadline: tokio::time::Instant,
) {
    let timed_out = tokio::select! {
        () = async {
            graceful.shutdown().await;
            tasks.wait_empty().await;
        } => false,
        () = tokio::time::sleep_until(deadline) => true,
    };
    if timed_out {
        tasks.close_and_abort_all();
        tasks.wait_empty().await;
    }
}

async fn serve_extension_listener(
    ext: Arc<MountedExtension>,
    listener: TcpListener,
    mut stop: watch::Receiver<Option<tokio::time::Instant>>,
    grace: std::time::Duration,
) {
    let graceful = GracefulShutdown::new();
    let tasks = TaskGroup::default();
    let builder = auto::Builder::new(tasks.clone());
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, peer)) = accepted else { continue };
                let ext = Arc::clone(&ext);
                let service = hyper::service::service_fn(move |req| {
                    let ext = Arc::clone(&ext);
                    async move { Ok::<_, Infallible>(ext.handle_http(req, peer.ip()).await) }
                });
                let conn = graceful.watch(builder.serve_connection(TokioIo::new(stream), service).into_owned());
                tasks.spawn(async move {
                    let _ = conn.await;
                });
            }
            changed = stop.changed() => {
                if changed.is_err() || stop.borrow().is_some() {
                    break;
                }
            }
        }
    }
    drop(listener);
    let deadline = (*stop.borrow()).unwrap_or_else(|| tokio::time::Instant::now() + grace);
    drain_listener(graceful, &tasks, deadline).await;
}
