use std::fmt::Write as _;

use hubdouble_model::ApiError;
use hubdouble_rest::Ctx;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Value {
    Text(String),
    List(Vec<Value>),
    Map(Vec<(String, Value)>),
}

impl Value {
    pub(crate) fn inspect(&self) -> String {
        let mut out = String::new();
        self.write_inspect(&mut out);
        out
    }

    fn write_inspect(&self, out: &mut String) {
        match self {
            Self::Text(text) => inspect_text(text, out),
            Self::List(items) => {
                out.push('[');
                for (at, item) in items.iter().enumerate() {
                    if at > 0 {
                        out.push_str(", ");
                    }
                    item.write_inspect(out);
                }
                out.push(']');
            }
            Self::Map(entries) => {
                out.push('{');
                for (at, (key, item)) in entries.iter().enumerate() {
                    if at > 0 {
                        out.push_str(", ");
                    }
                    inspect_text(key, out);
                    out.push_str(" => ");
                    item.write_inspect(out);
                }
                out.push('}');
            }
        }
    }
}

fn inspect_text(text: &str, out: &mut String) {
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
            '#' if matches!(chars.peek(), Some('{' | '$' | '@')) => out.push_str("\\#"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Conflict;

const DEPTH_LIMIT: usize = 32;

pub(crate) fn read(ctx: &Ctx<'_>) -> Result<Vec<(String, Value)>, ApiError> {
    let mut map = Vec::new();
    for (name, raw) in ctx.query().iter() {
        normalize(&mut map, name, raw).map_err(|_| ApiError::bad_request("Malformed request"))?;
    }
    Ok(map)
}

pub(crate) fn check(ctx: &Ctx<'_>) -> Result<(), ApiError> {
    if ctx.query().iter().any(|(name, _)| name.contains('[')) {
        read(ctx)?;
    }
    Ok(())
}

fn split(name: &str, depth: usize) -> (&str, &str) {
    if depth == 0 {
        return match name.bytes().skip(1).position(|b| b == b'[') {
            Some(at) => name.split_at(at + 1),
            None => (name, ""),
        };
    }
    if let Some(after) = name.strip_prefix("[]") {
        return ("[]", after);
    }
    if let Some(inner) = name.strip_prefix('[')
        && let Some(end) = inner.find(']')
    {
        return (&inner[..end], &inner[end + 1..]);
    }
    (name, "")
}

fn slot<'m>(map: &'m mut Vec<(String, Value)>, key: &str, empty: Value) -> &'m mut Value {
    let at = map.iter().position(|(k, _)| k == key).unwrap_or_else(|| {
        map.push((key.to_owned(), empty));
        map.len() - 1
    });
    &mut map[at].1
}

fn set(map: &mut Vec<(String, Value)>, key: &str, value: Value) {
    *slot(map, key, Value::Text(String::new())) = value;
}

fn holds(map: &[(String, Value)], name: &str) -> bool {
    if name.contains("[]") {
        return false;
    }
    let mut level = map;
    let mut parts = name.split(['[', ']']).filter(|p| !p.is_empty()).peekable();
    while let Some(part) = parts.next() {
        let Some((_, found)) = level.iter().find(|(k, _)| k == part) else {
            return false;
        };
        if parts.peek().is_none() {
            return true;
        }
        let Value::Map(inner) = found else {
            return false;
        };
        level = inner;
    }
    true
}

pub(crate) fn normalize(
    map: &mut Vec<(String, Value)>,
    name: &str,
    value: &str,
) -> Result<(), Conflict> {
    nest(map, name, value, 0)
}

fn nest(
    map: &mut Vec<(String, Value)>,
    name: &str,
    value: &str,
    depth: usize,
) -> Result<(), Conflict> {
    if depth >= DEPTH_LIMIT {
        return Err(Conflict);
    }
    let (key, after) = split(name, depth);
    if key.is_empty() || (key == "[]" && after.is_empty() && depth != 0) {
        return Ok(());
    }
    if after.is_empty() {
        set(map, key, Value::Text(value.to_owned()));
    } else if after == "[" {
        set(map, name, Value::Text(value.to_owned()));
    } else if after == "[]" {
        let Value::List(list) = slot(map, key, Value::List(Vec::new())) else {
            return Err(Conflict);
        };
        list.push(Value::Text(value.to_owned()));
    } else if let Some(rest) = after.strip_prefix("[]") {
        let child = rest
            .strip_prefix('[')
            .and_then(|c| c.strip_suffix(']'))
            .filter(|c| !c.is_empty() && !c.contains(['[', ']']))
            .unwrap_or(rest);
        let Value::List(items) = slot(map, key, Value::List(Vec::new())) else {
            return Err(Conflict);
        };
        match items.last_mut() {
            Some(Value::Map(newest)) if !holds(newest, child) => {
                nest(newest, child, value, depth + 1)?;
            }
            _ if child == "[]" => {
                if depth + 1 >= DEPTH_LIMIT {
                    return Err(Conflict);
                }
                items.push(Value::List(vec![Value::Text(value.to_owned())]));
            }
            _ => {
                let mut fresh = Vec::new();
                nest(&mut fresh, child, value, depth + 1)?;
                items.push(Value::Map(fresh));
            }
        }
    } else {
        let Value::Map(inner) = slot(map, key, Value::Map(Vec::new())) else {
            return Err(Conflict);
        };
        nest(inner, after, value, depth + 1)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(query: &[(&str, &str)]) -> Result<Option<Value>, Conflict> {
        let mut map = Vec::new();
        for (name, value) in query {
            normalize(&mut map, name, value)?;
        }
        Ok(map.into_iter().find(|(k, _)| k == "since").map(|(_, v)| v))
    }

    #[test]
    fn shapes_clash_as_live_github_reads_them() {
        // Given the query shapes that live gists/public answered on 2026-12-05
        let text = |s: &str| Some(Value::Text(s.to_owned()));

        // Then a later text replaces any shape, an unclosed bracket names another parameter,
        // and a list beside a map, or a text under a key that a map needs, clashes
        assert_eq!(read(&[("since[]", "a"), ("since", "t")]), Ok(text("t")));
        assert_eq!(read(&[("since[", "bad")]), Ok(None));
        assert_eq!(read(&[("since", "t"), ("since[", "bad")]), Ok(text("t")));
        assert_eq!(read(&[("since", "t"), ("since[]", "a")]), Err(Conflict));
        assert_eq!(
            read(&[("since[]", "a"), ("since[key]", "b")]),
            Err(Conflict)
        );
        assert_eq!(
            read(&[("since[key]", "b"), ("since[]", "a")]),
            Err(Conflict)
        );
        assert_eq!(
            read(&[("since[a]", "1"), ("since[a][b]", "2")]),
            Err(Conflict)
        );
        assert_eq!(
            read(&[("since[][a]", "1"), ("since[key]", "2")]),
            Err(Conflict)
        );
        assert_eq!(
            read(&[("since[][a]", "1"), ("since[][a][b]", "2")]),
            Err(Conflict)
        );
        assert!(matches!(
            read(&[("since[][a]", "1"), ("since[][a]", "2")]),
            Ok(Some(Value::List(items))) if items.len() == 2
        ));
        assert!(matches!(
            read(&[("since[]", "a"), ("since[][b]", "c")]),
            Ok(Some(Value::List(_)))
        ));
        assert!(matches!(
            read(&[("since[][b]", "c"), ("since[]", "a")]),
            Ok(Some(Value::List(_)))
        ));
        assert!(matches!(
            read(&[("since[a]", "1"), ("since[b]", "2")]),
            Ok(Some(Value::Map(_)))
        ));
    }

    #[test]
    fn a_top_level_name_keeps_its_stray_brackets() {
        // Given names that open with a bracket or close one never opened
        let text = |s: &str| Some(Value::Text(s.to_owned()));

        // Then each is a parameter of its own, as live gists/public read them on 2026-12-05
        assert_eq!(read(&[("since]", "bad")]), Ok(None));
        assert_eq!(read(&[("[since]", "bad")]), Ok(None));
        assert_eq!(read(&[("since", "t"), ("since]", "bad")]), Ok(text("t")));
        assert!(matches!(
            read(&[("since[a]", "1"), ("since]", "t")]),
            Ok(Some(Value::Map(_)))
        ));
        assert!(matches!(
            read(&[("since]", "1"), ("since[a]", "2")]),
            Ok(Some(Value::Map(_)))
        ));
    }

    #[test]
    fn nesting_stops_at_rack_depth_limit() {
        // Given names nested 31 and 32 levels below the parameter
        let name = |levels: usize, head: &str, tail: &str| {
            format!("since{head}{}{tail}", "[a]".repeat(levels))
        };

        // Then 31 levels read, and 32 are a malformed request, as live gists/public answered
        // on 2026-12-05 for plain, list and unclosed names
        for (head, tail) in [("", ""), ("[]", ""), ("", "[")] {
            assert!(
                read(&[(&name(31, head, tail), "1")]).is_ok(),
                "{head}{tail}"
            );
            assert_eq!(read(&[(&name(32, head, tail), "1")]), Err(Conflict));
        }
        assert_eq!(read(&[(&"[a]".repeat(100_000), "1")]), Err(Conflict));
        assert_eq!(
            read(&[(&format!("since{}", "[a]".repeat(100_000)), "1")]),
            Err(Conflict)
        );
    }

    #[test]
    fn a_shape_reads_as_ruby_inspects_it() {
        // Given the shapes behind two live 422 answers of gists/public on 2026-12-05
        let maps = read(&[("since[][x]", "1"), ("since[][]", "2")]);
        let lists = read(&[("since[][]", "a")]);

        // Then they print as GitHub printed them
        assert_eq!(
            maps.ok().flatten().map(|v| v.inspect()),
            Some(r#"[{"x" => "1"}]"#.to_owned())
        );
        assert_eq!(
            lists.ok().flatten().map(|v| v.inspect()),
            Some(r#"[["a"]]"#.to_owned())
        );
    }

    #[test]
    fn an_empty_child_key_nests_a_list() {
        // Given a list of lists, after a list of maps
        // Then the item is a list of its own, and after a map item Rack drops the value
        assert_eq!(
            read(&[("since[][]", "a")]),
            Ok(Some(Value::List(vec![Value::List(vec![Value::Text(
                "a".to_owned()
            )])])))
        );
        assert!(matches!(
            read(&[("since[][x]", "1"), ("since[][]", "2")]),
            Ok(Some(Value::List(items))) if items.len() == 1
        ));
    }
}
