//! The HTTP edge: environment parsing, listeners, the request pipeline, the error writer,
//! conditional requests, faults, `/_blobs`, mounted extensions and graceful shutdown.

mod blobs;
mod catalog;
mod config;
mod pipeline;

#[cfg(test)]
mod tests;

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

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
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;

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
        let mut mounted = Vec::with_capacity(resolved.len());
        if !resolved.is_empty() {
            let github_catalog: Arc<dyn GitHubCatalog> = Arc::new(
                catalog::StoreGitHubCatalog::new(services.store.clone(), services.config.clone()),
            );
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
    /// completes, drains open connections across every listener up to one shared
    /// `config.shutdown_grace` deadline, cancels and joins any remaining connection tasks, then
    /// stops webhook workers and extension shutdown hooks.
    pub async fn serve_all(&self, listeners: BoundListeners, shutdown: impl Future<Output = ()>) {
        let grace = self.inner.services.config.shutdown_grace;
        let (stop_tx, mut ext_tasks) = if listeners.extensions.is_empty() {
            (None, None)
        } else {
            let (tx, rx) = watch::channel(None::<tokio::time::Instant>);
            let mut tasks = JoinSet::new();
            for (name, ext_listener) in listeners.extensions {
                if let Some(ext) = self
                    .inner
                    .extensions
                    .iter()
                    .find(|e| e.name() == name)
                    .cloned()
                {
                    let ext_rx = rx.clone();
                    tasks.spawn(async move {
                        serve_extension_listener(ext, ext_listener, ext_rx, grace).await;
                    });
                }
            }
            (Some(tx), Some(tasks))
        };

        let graceful = GracefulShutdown::new();
        let builder = auto::Builder::new(TokioExecutor::new());
        let mut github_conns = JoinSet::new();
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                accepted = listeners.github.accept() => {
                    let Ok((stream, peer)) = accepted else { continue };
                    while github_conns.try_join_next().is_some() {}
                    let inner = self.inner.clone();
                    let service = hyper::service::service_fn(move |req| {
                        let inner = inner.clone();
                        async move { Ok::<_, Infallible>(inner.handle(req, peer.ip()).await) }
                    });
                    let conn = graceful.watch(builder.serve_connection(TokioIo::new(stream), service).into_owned());
                    github_conns.spawn(async move {
                        let _ = conn.await;
                    });
                }
                () = &mut shutdown => break,
            }
        }
        drop(listeners.github);
        let deadline = tokio::time::Instant::now() + grace;
        if let Some(tx) = &stop_tx {
            let _ = tx.send(Some(deadline));
        }
        let timed_out = tokio::select! {
            () = graceful.shutdown() => false,
            () = tokio::time::sleep_until(deadline) => true,
        };
        if timed_out {
            github_conns.abort_all();
        }
        while github_conns.join_next().await.is_some() {}
        if let Some(tasks) = &mut ext_tasks {
            while tasks.join_next().await.is_some() {}
        }
        self.inner.services.hooks.shutdown().await;
        for ext in self.inner.extensions.iter() {
            ext.shutdown().await;
        }
    }
}

async fn serve_extension_listener(
    ext: Arc<MountedExtension>,
    listener: TcpListener,
    mut stop: watch::Receiver<Option<tokio::time::Instant>>,
    grace: std::time::Duration,
) {
    let graceful = GracefulShutdown::new();
    let builder = auto::Builder::new(TokioExecutor::new());
    let mut conn_tasks = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, peer)) = accepted else { continue };
                while conn_tasks.try_join_next().is_some() {}
                let ext = Arc::clone(&ext);
                let service = hyper::service::service_fn(move |req| {
                    let ext = Arc::clone(&ext);
                    async move { Ok::<_, Infallible>(ext.handle_http(req, peer.ip()).await) }
                });
                let conn = graceful.watch(builder.serve_connection(TokioIo::new(stream), service).into_owned());
                conn_tasks.spawn(async move {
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
    let timed_out = tokio::select! {
        () = graceful.shutdown() => false,
        () = tokio::time::sleep_until(deadline) => true,
    };
    if timed_out {
        conn_tasks.abort_all();
    }
    while conn_tasks.join_next().await.is_some() {}
}
