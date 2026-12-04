use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use hubdouble_model::ApiError;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::query::Query;

/// Upper bound on [`FaultSpec::body_fill_bytes`] to prevent accidental memory exhaustion.
pub const MAX_BODY_FILL_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FaultSpec {
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub operation: Option<String>,
    #[serde(default)]
    pub query: BTreeMap<String, String>,
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub body: Option<serde_json::Value>,
    #[serde(default)]
    pub body_fill_bytes: Option<usize>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub delay_ms: u64,
    #[serde(default)]
    pub truncate_bytes: Option<usize>,
    #[serde(default)]
    pub abort_after_bytes: Option<usize>,
    #[serde(default)]
    pub count: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FaultRule {
    pub id: u64,
    #[serde(flatten)]
    pub spec: FaultSpec,
    #[serde(skip)]
    body: Option<Bytes>,
}

/// Request attributes matched against a [`FaultTable`].
#[derive(Debug, Clone, Copy)]
pub struct FaultQuery<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub operation: &'a str,
    pub query: &'a Query,
}

/// A matched fault rule ready to execute in the extension HTTP pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedFault {
    pub id: u64,
    pub status: Option<u16>,
    pub body: Option<Bytes>,
    pub headers: Vec<(String, String)>,
    pub delay: Duration,
    pub truncate_bytes: Option<usize>,
    pub abort_after_bytes: Option<usize>,
}

impl MatchedFault {
    /// Returns `true` when this fault replaces the handler response rather than transforming it.
    #[must_use]
    pub fn replaces_response(&self) -> bool {
        self.status.is_some() || self.body.is_some()
    }
}

/// Thread-safe, per-extension fault injection rule table.
#[derive(Default)]
pub struct FaultTable {
    has_rules: AtomicBool,
    rules: Mutex<(u64, Vec<FaultRule>)>,
}

impl FaultTable {
    #[must_use]
    pub fn new() -> FaultTable {
        FaultTable::default()
    }

    /// Validates and appends a fault rule, returning its assigned rule ID.
    ///
    /// # Errors
    ///
    /// `422` when `status` is outside `200..=599`, `count` is `0`, any header name or value is
    /// invalid, `body_fill_bytes` exceeds [`MAX_BODY_FILL_BYTES`], both `body` and
    /// `body_fill_bytes` are supplied, or the rule has no effect.
    pub fn add(&self, spec: FaultSpec) -> Result<u64, ApiError> {
        if let Some(status) = spec.status
            && !(200..=599).contains(&status)
        {
            return Err(ApiError::unprocessable(
                "status must be between 200 and 599",
            ));
        }
        if spec.count == Some(0) {
            return Err(ApiError::unprocessable("count must be at least 1"));
        }
        for (name, value) in &spec.headers {
            if HeaderName::from_bytes(name.as_bytes()).is_err() {
                return Err(ApiError::unprocessable(format!(
                    "invalid fault header name {name:?}"
                )));
            }
            if HeaderValue::from_str(value).is_err() {
                return Err(ApiError::unprocessable(format!(
                    "invalid fault header value for {name:?}"
                )));
            }
        }
        let body = match (&spec.body, spec.body_fill_bytes) {
            (Some(_), Some(_)) => {
                return Err(ApiError::unprocessable(
                    "set either body or body_fill_bytes, not both",
                ));
            }
            (None, Some(fill)) if fill > MAX_BODY_FILL_BYTES => {
                return Err(ApiError::unprocessable(format!(
                    "body_fill_bytes exceeds maximum of {MAX_BODY_FILL_BYTES}"
                )));
            }
            (Some(serde_json::Value::String(s)), None) => Some(Bytes::from(s.clone())),
            (Some(v), None) => Some(Bytes::from(v.to_string())),
            (None, Some(n)) => Some(fill_json_bytes(n)),
            (None, None) => None,
        };
        let has_effect = spec.status.is_some()
            || body.is_some()
            || !spec.headers.is_empty()
            || spec.delay_ms > 0
            || spec.truncate_bytes.is_some()
            || spec.abort_after_bytes.is_some();
        if !has_effect {
            return Err(ApiError::unprocessable(
                "fault must specify at least one action",
            ));
        }
        let mut rules = self.rules.lock();
        rules.0 += 1;
        let id = rules.0;
        rules.1.push(FaultRule { id, spec, body });
        self.has_rules.store(true, Ordering::Release);
        Ok(id)
    }

    #[must_use]
    pub fn list(&self) -> Vec<FaultRule> {
        self.rules.lock().1.clone()
    }

    pub fn clear(&self) {
        let mut rules = self.rules.lock();
        rules.1.clear();
        self.has_rules.store(false, Ordering::Release);
    }

    /// Removes the rule with `id`, returning `true` if one existed.
    pub fn remove(&self, id: u64) -> bool {
        let mut rules = self.rules.lock();
        let before = rules.1.len();
        rules.1.retain(|r| r.id != id);
        self.has_rules.store(!rules.1.is_empty(), Ordering::Release);
        rules.1.len() != before
    }

    /// Matches the first applicable rule, decrementing and removing finite rules as needed.
    #[must_use]
    pub fn take(&self, q: &FaultQuery<'_>) -> Option<MatchedFault> {
        if !self.has_rules.load(Ordering::Acquire) {
            return None;
        }
        let mut rules = self.rules.lock();
        let index = rules.1.iter().position(|r| r.matches(q))?;
        let rule = &mut rules.1[index];
        let matched = MatchedFault {
            id: rule.id,
            status: rule.spec.status,
            body: rule.body.clone(),
            headers: rule
                .spec
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            delay: Duration::from_millis(rule.spec.delay_ms),
            truncate_bytes: rule.spec.truncate_bytes,
            abort_after_bytes: rule.spec.abort_after_bytes,
        };
        if let Some(count) = &mut rule.spec.count {
            *count -= 1;
            if *count == 0 {
                rules.1.remove(index);
                self.has_rules.store(!rules.1.is_empty(), Ordering::Release);
            }
        }
        Some(matched)
    }
}

impl FaultRule {
    fn matches(&self, q: &FaultQuery<'_>) -> bool {
        let s = &self.spec;
        s.count != Some(0)
            && s.method
                .as_deref()
                .is_none_or(|m| m.eq_ignore_ascii_case(q.method))
            && s.operation.as_deref().is_none_or(|o| o == q.operation)
            && s.path.as_deref().is_none_or(|p| glob(p, q.path))
            && s.query
                .iter()
                .all(|(k, v)| q.query.get(k).is_some_and(|got| got == v))
    }
}

fn fill_json_bytes(len: usize) -> Bytes {
    if len == 0 {
        return Bytes::new();
    }
    if len == 1 {
        return Bytes::from_static(b"0");
    }
    if len < 16 {
        let mut buf = Vec::with_capacity(len);
        buf.extend_from_slice(b"{}");
        buf.resize(len, b' ');
        return Bytes::from(buf);
    }
    let mut buf = Vec::with_capacity(len);
    buf.extend_from_slice(br#"{"padding":""#);
    buf.resize(len - 2, b'a');
    buf.extend_from_slice(br#""}"#);
    Bytes::from(buf)
}

fn glob(pattern: &str, text: &str) -> bool {
    let Some((first, mut pat)) = pattern.split_once('*') else {
        return pattern == text;
    };
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    while let Some((segment, next)) = pat.split_once('*') {
        let Some(at) = rest.find(segment) else {
            return false;
        };
        rest = &rest[at + segment.len()..];
        pat = next;
    }
    rest.len() >= pat.len() && rest.ends_with(pat)
}
