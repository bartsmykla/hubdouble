use std::collections::BTreeMap;
use std::time::Duration;

use bytes::Bytes;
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
    /// `422` when `status` is outside `100..=599`, `body_fill_bytes` exceeds
    /// [`MAX_BODY_FILL_BYTES`], both `body` and `body_fill_bytes` are supplied, or the rule has
    /// no effect.
    pub fn add(&self, spec: FaultSpec) -> Result<u64, ApiError> {
        if let Some(status) = spec.status
            && !(100..=599).contains(&status)
        {
            return Err(ApiError::unprocessable(
                "status must be between 100 and 599",
            ));
        }
        if spec.body.is_some() && spec.body_fill_bytes.is_some() {
            return Err(ApiError::unprocessable(
                "set either body or body_fill_bytes, not both",
            ));
        }
        if let Some(fill) = spec.body_fill_bytes
            && fill > MAX_BODY_FILL_BYTES
        {
            return Err(ApiError::unprocessable(format!(
                "body_fill_bytes exceeds maximum of {MAX_BODY_FILL_BYTES}"
            )));
        }
        let has_effect = spec.status.is_some()
            || spec.body.is_some()
            || spec.body_fill_bytes.is_some()
            || !spec.headers.is_empty()
            || spec.delay_ms > 0
            || spec.truncate_bytes.is_some()
            || spec.abort_after_bytes.is_some();
        if !has_effect {
            return Err(ApiError::unprocessable(
                "fault must specify at least one action",
            ));
        }
        let body = match (&spec.body, spec.body_fill_bytes) {
            (Some(serde_json::Value::String(s)), None) => Some(Bytes::from(s.clone())),
            (Some(v), None) => Some(Bytes::from(v.to_string())),
            (None, Some(n)) => Some(fill_json_bytes(n)),
            (None, None) => None,
            (Some(_), Some(_)) => unreachable!("rejected above"),
        };
        let mut rules = self.rules.lock();
        rules.0 += 1;
        let id = rules.0;
        rules.1.push(FaultRule { id, spec, body });
        Ok(id)
    }

    #[must_use]
    pub fn list(&self) -> Vec<FaultRule> {
        self.rules.lock().1.clone()
    }

    pub fn clear(&self) {
        self.rules.lock().1.clear();
    }

    /// Removes the rule with `id`, returning `true` if one existed.
    pub fn remove(&self, id: u64) -> bool {
        let mut rules = self.rules.lock();
        let before = rules.1.len();
        rules.1.retain(|r| r.id != id);
        rules.1.len() != before
    }

    /// Matches the first applicable rule, decrementing and removing finite rules as needed.
    #[must_use]
    pub fn take(&self, q: &FaultQuery<'_>) -> Option<MatchedFault> {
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
    if len >= 16 {
        let mut buf = Vec::with_capacity(len);
        buf.extend_from_slice(br#"{"padding":""#);
        buf.resize(len - 2, b'a');
        buf.extend_from_slice(br#""}"#);
        Bytes::from(buf)
    } else {
        Bytes::from(vec![b'a'; len])
    }
}

fn glob(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(first) = parts.next() else {
        return text.is_empty();
    };
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}
