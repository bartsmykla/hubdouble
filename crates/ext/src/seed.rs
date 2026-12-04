use std::path::Path;

use hubdouble_model::ApiError;
use serde_json::Value;

use crate::extension::EnvLookup;

/// Parses a YAML or JSON seed file into a list of raw seed entries.
///
/// # Errors
///
/// `422` if the text cannot be decoded as a YAML or JSON sequence.
pub fn parse_seed_file(path: &Path, text: &str) -> Result<Vec<Value>, ApiError> {
    let parsed = if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
    {
        serde_json::from_str::<Vec<Value>>(text).map_err(|e| e.to_string())
    } else {
        serde_saphyr::from_str::<Vec<Value>>(text).map_err(|e| e.to_string())
    };
    parsed.map_err(|e| ApiError::unprocessable(format!("seed {}: {e}", path.display())))
}

/// Expands `{{env "NAME"}}` templates recursively inside every string of `value`.
///
/// # Errors
///
/// `422` when any referenced environment variable is unset or empty.
pub fn expand_env(value: &mut Value, env: &EnvLookup<'_>) -> Result<(), ApiError> {
    match value {
        Value::String(s) if s.contains("{{") => {
            *s = expand_templates(s, |name, args| match (name, args) {
                ("env", [var]) => env(var).filter(|v| !v.is_empty()).map(Some).ok_or_else(|| {
                    ApiError::unprocessable(format!(
                        "the environment variable {var} is unset or empty"
                    ))
                }),
                _ => Ok(None),
            })?;
        }
        Value::Array(items) => {
            for item in items {
                expand_env(item, env)?;
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                expand_env(item, env)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn expand_templates(
    text: &str,
    mut f: impl FnMut(&str, &[String]) -> Result<Option<String>, ApiError>,
) -> Result<String, ApiError> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let replaced = match parse_call(after) {
            Some((name, args, used)) => f(name, &args)?.map(|v| (v, used)),
            None => None,
        };
        if let Some((value, used)) = replaced {
            out.push_str(&value);
            rest = &after[used..];
        } else {
            out.push_str("{{");
            rest = after;
        }
    }
    out.push_str(rest);
    Ok(out)
}

fn parse_call(text: &str) -> Option<(&str, Vec<String>, usize)> {
    let body = text.trim_start();
    let name_len = body
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(body.len());
    let name = &body[..name_len];
    let mut rest = &body[name_len..];
    if name.is_empty() || !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let mut args = Vec::new();
    loop {
        rest = rest.trim_start();
        if let Some(tail) = rest.strip_prefix("}}") {
            if args.is_empty() {
                return None;
            }
            return Some((name, args, text.len() - tail.len()));
        }
        let quoted = rest.strip_prefix('"')?;
        let end = quoted.find('"')?;
        args.push(quoted[..end].to_owned());
        rest = &quoted[end + 1..];
    }
}

/// Escapes HTML metacharacters for minimal extension UI stubs.
#[must_use]
pub fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}
