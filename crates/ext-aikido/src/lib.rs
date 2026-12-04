//! Aikido Security REST API double extension for `hubdouble`.

mod admin;
mod error;
mod http;
mod model;
mod seed;
mod state;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use ::http::Method;
use hubdouble_ext::{
    ExtAdminRequest, ExtAdminResponse, ExtError, ExtFuture, ExtInit, ExtReply, ExtRequest,
    ExtSeedCtx, ExtStore, Extension, ExtensionFactory, ExtensionInfo, ResetCommit, SeedEntry,
    SeedRollback,
};
use hubdouble_model::Clock;
use serde_json::Value;

pub use error::AikidoError;
pub use model::{CodeRepo, Issue, IssueGroup, IssuedToken, LifecycleStatus, OAuthClient};

pub const NAME: &str = "aikido";
pub const DEFAULT_PORT: u16 = 8001;
pub const DEFAULT_TOKEN_TTL_SECONDS: i64 = 3600;
pub const MAX_TOKEN_TTL_SECONDS: i64 = 315_360_000;

fn extension_info() -> ExtensionInfo {
    ExtensionInfo {
        name: NAME,
        description: "Aikido Security REST API double (OAuth, code repositories, open issue groups, issues export)",
        default_port: DEFAULT_PORT,
        seed_kinds: &seed::SEED_KINDS,
        operations: &http::OPERATIONS,
        expose_health_probes: true,
    }
}

struct AikidoFactory;

/// Returns the [`ExtensionFactory`] for the Aikido service double.
#[must_use]
pub fn factory() -> Arc<dyn ExtensionFactory> {
    Arc::new(AikidoFactory)
}

impl ExtensionFactory for AikidoFactory {
    fn info(&self) -> ExtensionInfo {
        extension_info()
    }

    fn build(&self, init: ExtInit<'_>) -> Result<Arc<dyn Extension>, ExtError> {
        let get = |name: &str| (init.env)(name).filter(|v| !v.trim().is_empty());
        let token_ttl_seconds = match get("HUBDOUBLE_EXT_AIKIDO_TOKEN_TTL_SECONDS") {
            Some(raw) => raw
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|n| (1..=MAX_TOKEN_TTL_SECONDS).contains(n))
                .ok_or_else(|| ExtError::Config {
                    extension: NAME,
                    name: "HUBDOUBLE_EXT_AIKIDO_TOKEN_TTL_SECONDS".to_owned(),
                    value: raw,
                    reason: "expected an integer between 1 and 315360000",
                })?,
            None => DEFAULT_TOKEN_TTL_SECONDS,
        };
        let env_client = match (
            get("HUBDOUBLE_EXT_AIKIDO_CLIENT_ID"),
            get("HUBDOUBLE_EXT_AIKIDO_CLIENT_SECRET"),
        ) {
            (Some(client_id), Some(client_secret)) => Some(OAuthClient {
                client_id,
                client_secret,
                token_ttl_seconds,
            }),
            (Some(val), None) => {
                return Err(ExtError::Config {
                    extension: NAME,
                    name: "HUBDOUBLE_EXT_AIKIDO_CLIENT_ID".to_owned(),
                    value: val,
                    reason: "HUBDOUBLE_EXT_AIKIDO_CLIENT_SECRET must also be set",
                });
            }
            (None, Some(_)) => {
                return Err(ExtError::Config {
                    extension: NAME,
                    name: "HUBDOUBLE_EXT_AIKIDO_CLIENT_SECRET".to_owned(),
                    value: "<redacted>".to_owned(),
                    reason: "HUBDOUBLE_EXT_AIKIDO_CLIENT_ID must also be set",
                });
            }
            (None, None) => None,
        };
        let mut initial = state::AikidoState::default();
        if let Some(client) = &env_client {
            initial.insert_client(client.clone())?;
        }
        Ok(Arc::new(AikidoExtension {
            store: Arc::new(ExtStore::new(initial)),
            clock: init.clock,
            default_ttl: token_ttl_seconds,
            env_client,
        }))
    }
}

struct AikidoExtension {
    store: Arc<ExtStore<state::AikidoState>>,
    clock: Arc<dyn Clock>,
    default_ttl: i64,
    env_client: Option<OAuthClient>,
}

impl Extension for AikidoExtension {
    fn info(&self) -> ExtensionInfo {
        extension_info()
    }

    fn operation_id(&self, method: &Method, path: &str) -> &'static str {
        http::operation_id(method, path)
    }

    fn load_seed(
        &self,
        entries: Vec<SeedEntry>,
        ctx: &ExtSeedCtx<'_>,
    ) -> Result<SeedRollback, ExtError> {
        let seeded =
            seed::build_seeded_state(entries, ctx, self.default_ttl, self.env_client.as_ref())?;
        let (prev_state, prev_snapshot) = self.store.replace_and_snapshot(seeded);
        let store = Arc::clone(&self.store);
        Ok(Box::new(move || {
            store.restore_snapshot(prev_state, prev_snapshot);
        }))
    }

    fn apply_admin_kind(
        &self,
        kind: &str,
        body: Value,
        ctx: &ExtSeedCtx<'_>,
    ) -> Result<Value, ExtError> {
        seed::apply_admin_kind(&self.store, kind, body, ctx, self.default_ttl)
            .map_err(ExtError::from)
    }

    fn prepare_reset(&self) -> Result<ResetCommit, ExtError> {
        let store = Arc::clone(&self.store);
        let now = self.clock.now();
        Ok(Box::new(move || {
            store.reset_with(|state, snap| state.restore_from_at(snap, now));
        }))
    }

    fn handle(&self, req: ExtRequest) -> ExtFuture<ExtReply> {
        let reply = http::handle(&self.store, self.clock.as_ref(), &req);
        Box::pin(std::future::ready(reply))
    }

    fn handle_admin(&self, req: ExtAdminRequest) -> ExtFuture<ExtAdminResponse> {
        let reply = admin::handle_admin(&self.store, &req);
        Box::pin(std::future::ready(reply))
    }
}
