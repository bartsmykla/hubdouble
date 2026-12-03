use http::HeaderMap;
use hubdouble_model::ApiError;
pub use hubdouble_model::equal_in_constant_time;

use crate::credential::credential;

/// Checks the admin API's `Authorization: Bearer <HUBDOUBLE_ADMIN_TOKEN>`.
///
/// # Errors
///
/// `401` when the header is missing or holds another value.
pub fn authenticate_admin(headers: &HeaderMap, admin_token: &str) -> Result<(), ApiError> {
    let given = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| credential(v.as_bytes()))
        .ok_or_else(ApiError::unauthorized)?;
    if equal_in_constant_time(given.as_bytes(), admin_token.as_bytes()) {
        Ok(())
    } else {
        Err(ApiError::unauthorized())
    }
}
