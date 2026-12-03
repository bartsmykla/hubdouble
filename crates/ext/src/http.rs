use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;

use bytes::Bytes;
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use http::{HeaderMap, Method, StatusCode};
use http_body_util::Full;
use hubdouble_model::{ApiError, Clock, FieldError};
use serde::Serialize;
use serde_json::{Value, json};

use crate::body::ByteChunkStream;
use crate::catalog::GitHubCatalog;
use crate::query::Query;

pub const JSON_CONTENT_TYPE: &str = "application/json; charset=utf-8";
pub const HTML_CONTENT_TYPE: &str = "text/html; charset=utf-8";
pub const TEXT_CONTENT_TYPE: &str = "text/plain; charset=utf-8";

/// Parsed HTTP request passed to [`crate::Extension::handle`].
#[derive(Debug, Clone)]
pub struct ExtRequest {
    pub method: Method,
    pub path: String,
    pub raw_query: Option<String>,
    pub query: Query,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub peer: IpAddr,
}

/// Payload returned by an extension handler before fault transformation and HTTP framing.
pub enum ExtReplyBody {
    Bytes(Bytes),
    Chunks(Vec<Bytes>),
    Stream(ByteChunkStream),
}

impl fmt::Debug for ExtReplyBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExtReplyBody::Bytes(b) => f.debug_tuple("Bytes").field(&b.len()).finish(),
            ExtReplyBody::Chunks(c) => f.debug_tuple("Chunks").field(&c.len()).finish(),
            ExtReplyBody::Stream(_) => f.debug_tuple("Stream").finish_non_exhaustive(),
        }
    }
}

impl ExtReplyBody {
    #[must_use]
    pub fn into_bytes(self) -> Bytes {
        match self {
            ExtReplyBody::Bytes(b) => b,
            ExtReplyBody::Chunks(chunks) => {
                let total: usize = chunks.iter().map(Bytes::len).sum();
                let mut out = Vec::with_capacity(total);
                for chunk in chunks {
                    out.extend_from_slice(&chunk);
                }
                Bytes::from(out)
            }
            ExtReplyBody::Stream(mut next) => {
                let mut out = Vec::new();
                while let Some(chunk) = next() {
                    out.extend_from_slice(&chunk);
                }
                Bytes::from(out)
            }
        }
    }
}

/// Response returned by [`crate::Extension::handle`].
#[derive(Debug)]
pub struct ExtReply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: ExtReplyBody,
    pub actor: Option<String>,
}

impl ExtReply {
    #[must_use]
    pub fn raw(status: StatusCode, content_type: &'static str, body: impl Into<Bytes>) -> ExtReply {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
        ExtReply {
            status,
            headers,
            body: ExtReplyBody::Bytes(body.into()),
            actor: None,
        }
    }

    #[must_use]
    pub fn chunks(status: StatusCode, content_type: &'static str, chunks: Vec<Bytes>) -> ExtReply {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
        ExtReply {
            status,
            headers,
            body: ExtReplyBody::Chunks(chunks),
            actor: None,
        }
    }

    #[must_use]
    pub fn stream(
        status: StatusCode,
        content_type: &'static str,
        next: ByteChunkStream,
    ) -> ExtReply {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
        ExtReply {
            status,
            headers,
            body: ExtReplyBody::Stream(next),
            actor: None,
        }
    }

    #[must_use]
    pub fn empty(status: StatusCode) -> ExtReply {
        ExtReply {
            status,
            headers: HeaderMap::new(),
            body: ExtReplyBody::Bytes(Bytes::new()),
            actor: None,
        }
    }

    #[must_use]
    pub fn html(status: StatusCode, html: impl Into<Bytes>) -> ExtReply {
        ExtReply::raw(status, HTML_CONTENT_TYPE, html)
    }

    #[must_use]
    pub fn json<T: Serialize + ?Sized>(status: StatusCode, value: &T) -> ExtReply {
        match serde_json::to_vec(value) {
            Ok(bytes) => ExtReply::raw(status, JSON_CONTENT_TYPE, bytes),
            Err(e) => ExtReply::raw(
                StatusCode::INTERNAL_SERVER_ERROR,
                JSON_CONTENT_TYPE,
                json!({ "error": "serialization_error", "message": e.to_string() }).to_string(),
            ),
        }
    }

    #[must_use]
    pub fn header(mut self, name: HeaderName, value: HeaderValue) -> ExtReply {
        self.headers.insert(name, value);
        self
    }

    #[must_use]
    pub fn with_actor(mut self, actor: impl Into<String>) -> ExtReply {
        self.actor = Some(actor.into());
        self
    }
}

/// Admin request routed to an extension under `/_hubdouble/extensions/{name}/...`.
pub struct ExtAdminRequest {
    pub method: Method,
    pub subpath: Vec<String>,
    pub query: Query,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub github: Arc<dyn GitHubCatalog>,
    pub clock: Arc<dyn Clock>,
}

pub type ExtAdminResponse = hyper::Response<Full<Bytes>>;

#[must_use]
pub fn admin_empty_response() -> ExtAdminResponse {
    let mut response = hyper::Response::new(Full::new(Bytes::new()));
    *response.status_mut() = StatusCode::NO_CONTENT;
    response
}

#[must_use]
pub fn admin_json_response<T: Serialize + ?Sized>(
    status: StatusCode,
    value: &T,
) -> ExtAdminResponse {
    match serde_json::to_vec(value) {
        Ok(body) => {
            let mut response = hyper::Response::new(Full::new(Bytes::from(body)));
            *response.status_mut() = status;
            response
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static(JSON_CONTENT_TYPE));
            response
        }
        Err(e) => admin_error_response(&ApiError::internal(e.to_string())),
    }
}

#[must_use]
pub fn admin_error_response(e: &ApiError) -> ExtAdminResponse {
    #[derive(Serialize)]
    struct Body<'a> {
        message: &'a str,
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        errors: &'a [FieldError],
        documentation_url: &'a str,
        status: String,
    }
    let body = serde_json::to_vec(&Body {
        message: &e.message,
        errors: &e.errors,
        documentation_url: &e.documentation_url,
        status: e.status.to_string(),
    })
    .unwrap_or_default();
    let mut response = hyper::Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() =
        StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(JSON_CONTENT_TYPE));
    response
}

/// Parses a JSON admin request body, treating an empty/whitespace body as `{}`.
///
/// # Errors
///
/// `400` when the bytes are not valid JSON.
pub fn parse_json_body(bytes: &[u8]) -> Result<Value, ApiError> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice(bytes).map_err(|_| ApiError::bad_request("Problems parsing JSON"))
}
