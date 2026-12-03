use std::net::SocketAddr;

use hubdouble_model::ApiError;

#[derive(Debug, thiserror::Error)]
pub enum ExtError {
    #[error("extension {extension}: {name}={value:?} is not valid: {reason}")]
    Config {
        extension: &'static str,
        name: String,
        value: String,
        reason: &'static str,
    },
    #[error("duplicate listener address {addr} between {first} and {second}")]
    DuplicateAddr {
        addr: SocketAddr,
        first: String,
        second: String,
    },
    #[error("unknown extension {0:?}")]
    UnknownExtension(String),
    #[error("duplicate extension {0:?}")]
    DuplicateExtension(String),
    #[error("seed error: {0}")]
    Seed(Box<ApiError>),
    #[error("admin error: {0}")]
    Admin(Box<ApiError>),
    #[error("injected stream abort")]
    StreamAborted,
}

impl From<ApiError> for ExtError {
    fn from(e: ApiError) -> ExtError {
        ExtError::Seed(Box::new(e))
    }
}

impl ExtError {
    #[must_use]
    pub fn seed(e: ApiError) -> ExtError {
        ExtError::Seed(Box::new(e))
    }

    #[must_use]
    pub fn admin(e: ApiError) -> ExtError {
        ExtError::Admin(Box::new(e))
    }

    #[must_use]
    pub fn into_api_error(self) -> ApiError {
        match self {
            ExtError::Seed(e) | ExtError::Admin(e) => *e,
            other => ApiError::unprocessable(other.to_string()),
        }
    }
}
