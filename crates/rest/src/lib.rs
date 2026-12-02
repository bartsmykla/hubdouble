mod ctx;
mod media;
mod params;
mod rate;
mod registry;
mod reply;
mod selected;

pub use ctx::{Access, Ctx, Page, PageLimit, Parts};
pub use media::{
    GithubMedia, MediaRange, Vnd, accept_header, media_ranges, media_type, ranked,
    unsupported_ranges,
};
pub use params::{Params, Query};
pub use rate::{API_VERSIONS, RateLimit};
pub use registry::{Entry, OperationInfo, Registry, Route};
pub use reply::{JSON, Reply};
pub use selected::selected_repositories;

use hubdouble_model::ApiError;

pub type Handler = fn(&mut Ctx<'_>) -> Result<Reply, ApiError>;

#[cfg(test)]
mod selected_tests;
#[cfg(test)]
mod tests;
