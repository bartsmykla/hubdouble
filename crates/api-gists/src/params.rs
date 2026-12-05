#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Value {
    Text(String),
    List(Vec<Value>),
    Map(Vec<(String, Value)>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Conflict;

fn split(name: &str) -> Option<(&str, &str)> {
    let rest = name.trim_start_matches(['[', ']']);
    let end = rest.find(['[', ']']).unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    Some((&rest[..end], rest[end..].trim_start_matches(']')))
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

fn fresh(name: &str, value: &str) -> Result<Value, Conflict> {
    let mut map = Vec::new();
    normalize(&mut map, name, value)?;
    Ok(Value::Map(map))
}

pub(crate) fn normalize(
    map: &mut Vec<(String, Value)>,
    name: &str,
    value: &str,
) -> Result<(), Conflict> {
    let Some((key, after)) = split(name) else {
        return Ok(());
    };
    if after.is_empty() {
        set(map, key, Value::Text(value.to_owned()));
    } else if after == "[" {
        set(map, name, Value::Text(value.to_owned()));
    } else if after == "[]" {
        let Value::List(list) = slot(map, key, Value::List(Vec::new())) else {
            return Err(Conflict);
        };
        list.push(Value::Text(value.to_owned()));
    } else if let Some(child) = after.strip_prefix("[]") {
        let child = child
            .strip_prefix('[')
            .and_then(|c| c.strip_suffix(']'))
            .filter(|c| !c.contains(['[', ']']))
            .unwrap_or(child);
        let Value::List(items) = slot(map, key, Value::List(Vec::new())) else {
            return Err(Conflict);
        };
        match items.last_mut() {
            Some(Value::Map(newest)) if !holds(newest, child) => {
                normalize(newest, child, value)?;
            }
            _ => items.push(fresh(child, value)?),
        }
    } else {
        let Value::Map(inner) = slot(map, key, Value::Map(Vec::new())) else {
            return Err(Conflict);
        };
        normalize(inner, after, value)?;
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
}
