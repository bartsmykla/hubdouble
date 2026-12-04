use hubdouble_ext::ExtError;
use hubdouble_model::ApiError;

#[derive(Debug, thiserror::Error)]
pub enum AikidoError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error("{0} already exists")]
    Conflict(&'static str),
}

impl From<AikidoError> for ApiError {
    fn from(e: AikidoError) -> ApiError {
        match e {
            AikidoError::Invalid(msg) => ApiError::unprocessable(msg),
            AikidoError::NotFound(_) => ApiError::not_found(),
            AikidoError::Conflict(what) => {
                ApiError::unprocessable(format!("{what} already exists"))
            }
        }
    }
}

impl From<AikidoError> for ExtError {
    fn from(e: AikidoError) -> ExtError {
        ExtError::admin(ApiError::from(e))
    }
}
