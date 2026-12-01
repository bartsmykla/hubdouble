use serde::Serialize;

pub const DOCS: &str = "https://docs.github.com/rest";

/// The most characters that GitHub keeps in the body of an issue, a pull request, a review or a
/// comment on one of them.
pub const MAX_BODY_CHARS: usize = 65_536;

/// Whether `body` has more than [`MAX_BODY_CHARS`] characters.
#[must_use]
pub fn body_too_long(body: &str) -> bool {
    body.len() > MAX_BODY_CHARS && body.chars().nth(MAX_BODY_CHARS).is_some()
}

/// GitHub's message for a body over [`MAX_BODY_CHARS`] characters, which starts with `body` or
/// `Body` as the endpoint writes it.
#[must_use]
pub fn body_too_long_message(word: &str) -> String {
    format!("{word} is too long (maximum is {MAX_BODY_CHARS} characters)")
}

/// One entry of a `422` answer's `errors[]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldError {
    pub resource: String,
    pub field: String,
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The rejected input, which GitHub echoes for some fields (an invalid list cursor).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
}

/// An error at the HTTP edge, written as GitHub's `{"message", "documentation_url", "status"}`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{status} {message}")]
pub struct ApiError {
    pub status: u16,
    pub message: String,
    pub documentation_url: String,
    pub errors: Vec<FieldError>,
    /// `errors` written as one string instead of a list, as GitHub writes a model's
    /// `Validation failed: ...` text. It replaces `errors` when set.
    pub errors_text: Option<Box<str>>,
    /// Extra response headers, such as `X-Accepted-GitHub-Permissions` or `X-GitHub-SSO`.
    pub headers: Vec<(&'static str, String)>,
}

impl ApiError {
    #[must_use]
    pub fn new(status: u16, message: impl Into<String>) -> ApiError {
        ApiError {
            status,
            message: message.into(),
            documentation_url: DOCS.to_owned(),
            errors: Vec::new(),
            errors_text: None,
            headers: Vec::new(),
        }
    }

    /// GitHub's `Validation Failed` 422 for a body over [`MAX_BODY_CHARS`] characters: one error
    /// of `resource`, `code` and `field` with [`body_too_long_message`] of `word`.
    #[must_use]
    pub fn body_too_long(resource: &str, code: &str, field: &str, word: &str) -> ApiError {
        ApiError::unprocessable("Validation Failed").with_error(FieldError {
            resource: resource.to_owned(),
            field: field.to_owned(),
            code: code.to_owned(),
            message: Some(body_too_long_message(word)),
            value: None,
        })
    }

    #[must_use]
    pub fn bad_request(message: impl Into<String>) -> ApiError {
        ApiError::new(400, message)
    }

    #[must_use]
    pub fn unauthorized() -> ApiError {
        ApiError::new(401, "Bad credentials")
    }

    #[must_use]
    pub fn forbidden(message: impl Into<String>) -> ApiError {
        ApiError::new(403, message)
    }

    #[must_use]
    pub fn not_found() -> ApiError {
        ApiError::new(404, "Not Found")
    }

    #[must_use]
    pub fn conflict(message: impl Into<String>) -> ApiError {
        ApiError::new(409, message)
    }

    #[must_use]
    pub fn unprocessable(message: impl Into<String>) -> ApiError {
        ApiError::new(422, message)
    }

    #[must_use]
    pub fn internal(message: impl Into<String>) -> ApiError {
        ApiError::new(500, message)
    }

    /// The `501` of an operation, or a contract stub, that has no implementation yet.
    #[must_use]
    pub fn not_implemented(operation_id: &str) -> ApiError {
        ApiError::new(
            501,
            format!("hubdouble does not implement {operation_id} yet"),
        )
    }

    #[must_use]
    pub fn with_docs(mut self, url: impl Into<String>) -> ApiError {
        self.documentation_url = url.into();
        self
    }

    /// The same error without `documentation_url`, for the answers that GitHub sends without
    /// one.
    #[must_use]
    pub fn without_docs(mut self) -> ApiError {
        self.documentation_url = String::new();
        self
    }

    #[must_use]
    pub fn with_error(mut self, e: FieldError) -> ApiError {
        self.errors.push(e);
        self
    }

    #[must_use]
    pub fn with_errors_text(mut self, text: impl Into<Box<str>>) -> ApiError {
        self.errors_text = Some(text.into());
        self
    }

    #[must_use]
    pub fn with_header(mut self, name: &'static str, value: impl Into<String>) -> ApiError {
        self.headers.push((name, value.into()));
        self
    }
}
