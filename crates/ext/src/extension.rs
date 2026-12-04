use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use http::Method;
use hubdouble_model::Clock;
use serde_json::Value;

use crate::catalog::GitHubCatalog;
use crate::config::{ExtConfig, ExtensionInfo, Readiness};
use crate::error::ExtError;
use crate::http::{ExtAdminRequest, ExtAdminResponse, ExtReply, ExtRequest};

pub type EnvLookup<'a> = dyn Fn(&str) -> Option<String> + 'a;
pub type ExtFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type SeedRollback = Box<dyn FnOnce() + Send>;
pub type ResetCommit = Box<dyn FnOnce() + Send>;

/// Startup context handed to [`ExtensionFactory::build`].
pub struct ExtInit<'a> {
    pub config: ExtConfig,
    pub clock: Arc<dyn Clock>,
    pub env: &'a EnvLookup<'a>,
    pub github: Arc<dyn GitHubCatalog>,
}

/// One seed entry already expanded with `{{env "..."}}` and tagged with its 1-based file position.
#[derive(Debug, Clone)]
pub struct SeedEntry {
    pub position: usize,
    pub kind: &'static str,
    pub body: Value,
}

/// Context passed when applying startup seed entries or dynamic admin seed objects.
pub struct ExtSeedCtx<'a> {
    pub clock: &'a dyn Clock,
    pub env: &'a EnvLookup<'a>,
    pub github: &'a dyn GitHubCatalog,
}

/// Static descriptor and startup constructor for a service double extension.
pub trait ExtensionFactory: Send + Sync + 'static {
    fn info(&self) -> ExtensionInfo;

    /// Parses any extension-specific environment variables and builds a running extension.
    ///
    /// # Errors
    ///
    /// [`ExtError::Config`] when an extension-specific variable is invalid.
    fn build(&self, init: ExtInit<'_>) -> Result<Arc<dyn Extension>, ExtError>;
}

/// A live external service double mounted alongside GitHub.
pub trait Extension: Send + Sync + 'static {
    fn info(&self) -> ExtensionInfo;

    fn readiness(&self) -> Readiness {
        Readiness::Ready
    }

    fn operation_id(&self, _method: &Method, _path: &str) -> &'static str {
        ""
    }

    /// Applies startup seed entries atomically, records the post-seed reset snapshot, and returns
    /// a synchronous rollback closure that restores the prior live state and reset snapshot if a
    /// sibling service's seed fails or panics. When every service succeeds, the caller drops the
    /// returned [`SeedRollback`] without invoking it; values captured by the closure must be safe
    /// to drop without panicking.
    ///
    /// # Errors
    ///
    /// [`ExtError::Seed`] naming the entry position on validation failure.
    fn load_seed(
        &self,
        entries: Vec<SeedEntry>,
        ctx: &ExtSeedCtx<'_>,
    ) -> Result<SeedRollback, ExtError>;

    /// Applies a single object sent to `POST /_hubdouble/extensions/{name}/{kind}`.
    ///
    /// # Errors
    ///
    /// [`ExtError::Admin`] or [`ExtError::Seed`] on validation failure.
    fn apply_admin_kind(
        &self,
        kind: &str,
        body: Value,
        ctx: &ExtSeedCtx<'_>,
    ) -> Result<Value, ExtError>;

    /// Validates and prepares a reset without mutating live state yet, returning a synchronous
    /// commit closure so coordinated multi-service resets never leave services at different
    /// generations.
    ///
    /// Fallible work and I/O belong in `prepare_reset`; the returned [`ResetCommit`] runs while
    /// GitHub's store write lock is held and should only swap or restore the extension's own state.
    ///
    /// # Errors
    ///
    /// [`ExtError`] if reset cannot proceed.
    fn prepare_reset(&self) -> Result<ResetCommit, ExtError>;

    /// Restores extension state to its post-seed snapshot while preserving monotonic ID sequences.
    ///
    /// # Errors
    ///
    /// [`ExtError`] if reset cannot complete.
    fn reset(&self) -> Result<(), ExtError> {
        let commit = self.prepare_reset()?;
        commit();
        Ok(())
    }

    /// Serves one request received on this extension's TCP listener.
    fn handle(&self, req: ExtRequest) -> ExtFuture<ExtReply>;

    /// Handles extension-specific admin routes under `/_hubdouble/extensions/{name}/...`.
    fn handle_admin(&self, req: ExtAdminRequest) -> ExtFuture<ExtAdminResponse>;

    /// Runs after the extension's listener stops accepting and open connections drain.
    fn shutdown(&self) -> ExtFuture<()> {
        Box::pin(std::future::ready(()))
    }
}
