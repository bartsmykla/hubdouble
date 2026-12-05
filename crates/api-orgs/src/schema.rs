use std::fmt::Write as _;

use hubdouble_model::ApiError;
use serde_json::{Map, Value};

pub enum Kind {
    Text,
    Number,
    Texts,
    Member(&'static [&'static str]),
}

pub struct Field {
    pub name: &'static str,
    pub kind: Kind,
    pub nullable: bool,
}

pub const fn field(name: &'static str, kind: Kind) -> Field {
    Field {
        name,
        kind,
        nullable: false,
    }
}

pub const fn nullable(name: &'static str, kind: Kind) -> Field {
    Field {
        name,
        kind,
        nullable: true,
    }
}

/// Checks a request body against the request schema of its operation, in the order of
/// `fields`, and answers a refusal as GitHub's JSON schema validator does: `422` with
/// `Invalid request.` and one line for each wrong member, without `errors`.
pub fn check(
    body: &Map<String, Value>,
    fields: &[Field],
    required: &[&'static str],
) -> Result<(), ApiError> {
    let mut lines = Vec::new();
    for field in fields {
        let Some(value) = body.get(field.name) else {
            continue;
        };
        if field.nullable && value.is_null() {
            continue;
        }
        let wrong = |kind: &str| {
            format!(
                "For 'properties/{}', {} is not {kind}.",
                field.name,
                inspect(value)
            )
        };
        match (&field.kind, value) {
            (Kind::Text, Value::String(_)) | (Kind::Number, Value::Number(_)) => {}
            (Kind::Text, _) => lines.push(wrong("a string")),
            (Kind::Number, _) => lines.push(wrong("a number")),
            (Kind::Texts, Value::Array(items)) => lines.extend(
                items
                    .iter()
                    .filter(|item| !item.is_string())
                    .map(|item| format!("For 'items', {} is not a string.", inspect(item))),
            ),
            (Kind::Texts, _) => lines.push(wrong("an array")),
            (Kind::Member(members), value) => {
                if value.as_str().is_none_or(|text| !members.contains(&text)) {
                    let names: Vec<String> = members.iter().map(|m| format!("\"{m}\"")).collect();
                    lines.push(format!(
                        "{} is not a member of [{}].",
                        as_text(value),
                        names.join(", ")
                    ));
                }
                if !value.is_string() {
                    lines.push(wrong("a string"));
                }
            }
        }
    }
    let mut missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|name| !body.contains_key(*name))
        .collect();
    if !missing.is_empty() {
        missing.sort_unstable();
        let verb = if missing.len() == 1 {
            "wasn't"
        } else {
            "weren't"
        };
        lines.push(format!("\"{}\" {verb} supplied.", missing.join("\", \"")));
    }
    if lines.is_empty() {
        return Ok(());
    }
    Err(ApiError::unprocessable(format!(
        "Invalid request.\n\n{}",
        lines.join("\n")
    )))
}

fn as_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => inspect(other),
    }
}

fn inspect(value: &Value) -> String {
    match value {
        Value::Null => "nil".to_owned(),
        Value::String(s) => ruby_string(s),
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(inspect).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(fields) => {
            let fields: Vec<String> = fields
                .iter()
                .map(|(k, v)| format!("{}=>{}", ruby_string(k), inspect(v)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() => ruby_float(f),
            _ => n.to_string(),
        },
        other @ Value::Bool(_) => other.to_string(),
    }
}

fn ruby_float(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    let scientific = format!("{value:e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let Ok(exponent) = exponent.parse::<i32>() else {
        return scientific;
    };
    let (sign, mantissa) = mantissa
        .strip_prefix('-')
        .map_or(("", mantissa), |m| ("-", m));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let point = exponent + 1;
    let count = i32::try_from(digits.len()).unwrap_or(i32::MAX);
    if point < -3 || (point > 15 && point >= count) {
        let (first, rest) = digits.split_at(1);
        let rest = if rest.is_empty() { "0" } else { rest };
        let exp_sign = if exponent < 0 { '-' } else { '+' };
        return format!(
            "{sign}{first}.{rest}e{exp_sign}{:02}",
            exponent.unsigned_abs()
        );
    }
    if point <= 0 {
        let zeros = "0".repeat(usize::try_from(-point).unwrap_or(0));
        return format!("{sign}0.{zeros}{digits}");
    }
    if point >= count {
        let zeros = "0".repeat(usize::try_from(point - count).unwrap_or(0));
        return format!("{sign}{digits}{zeros}.0");
    }
    let (whole, fraction) = digits.split_at(usize::try_from(point).unwrap_or(0));
    format!("{sign}{whole}.{fraction}")
}

fn ruby_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\u{1b}' => out.push_str("\\e"),
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\u{b}' => out.push_str("\\v"),
            '#' if matches!(chars.peek(), Some('{' | '$' | '@')) => out.push_str("\\#"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
