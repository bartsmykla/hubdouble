//! Extension contract and shared runtime primitives for external service doubles in `hubdouble`.

mod blocking;
mod body;
mod catalog;
mod config;
mod error;
mod extension;
mod faults;
mod http;
mod log;
mod pipeline;
mod query;
mod seed;
mod state;

pub use blocking::off_the_workers;
pub use body::{ByteChunkStream, ExtBody};
pub use catalog::{EmptyGitHubCatalog, GitHubCatalog, GitHubRepoRef};
pub use config::{
    ExtConfig, ExtensionInfo, Readiness, ResolvedExtension, env_prefix, parse_addr,
    resolve_extensions,
};
pub use error::ExtError;
pub use extension::{
    EnvLookup, ExtFuture, ExtInit, ExtSeedCtx, Extension, ExtensionFactory, ResetCommit, SeedEntry,
    SeedRollback,
};
pub use faults::{FaultQuery, FaultRule, FaultSpec, FaultTable, MAX_BODY_FILL_BYTES, MatchedFault};
pub use http::{
    ExtAdminRequest, ExtAdminResponse, ExtReply, ExtReplyBody, ExtRequest, HTML_CONTENT_TYPE,
    JSON_CONTENT_TYPE, TEXT_CONTENT_TYPE, admin_empty_response, admin_error_response,
    admin_json_response, parse_json_body,
};
pub use log::{
    ExtLog, ExtLogRecord, ExtLogSink, ExtLogged, ExtMetrics, LOG_CAPACITY, LogGone, MetricsSnapshot,
};
pub use pipeline::MountedExtension;
pub use query::{Query, decode_form_component, decode_segment};
pub use seed::{expand_env, html_escape, parse_seed_file};
pub use state::{ExtState, ExtStore};

#[cfg(test)]
mod tests;
