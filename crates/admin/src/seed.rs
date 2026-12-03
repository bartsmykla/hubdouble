use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use hubdouble_ext::{ExtensionInfo, MountedExtension, SeedEntry};
use hubdouble_git::Git;
use hubdouble_model::{ApiError, Clock, FieldError, Token};
use hubdouble_store::{Counters, Sequence, Tokens, TxMut};
use serde_json::Value;

use crate::{KindApply, SeedCtx};

pub(crate) struct Entry {
    pub position: usize,
    pub kind: &'static str,
    pub apply: KindApply,
    pub body: Value,
}

fn at(position: usize, kind: &str, mut e: ApiError) -> ApiError {
    e.message = format!("seed entry {position} ({kind}): {}", e.message);
    e
}

pub(crate) fn parse(path: &Path, text: &str) -> Result<Vec<Value>, ApiError> {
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

pub(crate) struct PreparedSeed {
    pub github: Vec<Entry>,
    pub extensions: HashMap<&'static str, Vec<SeedEntry>>,
}

pub(crate) fn prepare_with_extensions(
    values: Vec<Value>,
    kinds: &[(&'static str, KindApply)],
    extensions: &[Arc<MountedExtension>],
    compiled_extensions: &[ExtensionInfo],
    env: &dyn Fn(&str) -> Option<String>,
    base: Option<&Path>,
) -> Result<PreparedSeed, ApiError> {
    let mut github = Vec::with_capacity(values.len());
    let mut ext_entries: HashMap<&'static str, Vec<SeedEntry>> = HashMap::new();
    for (i, v) in values.into_iter().enumerate() {
        let position = i + 1;
        let Value::Object(mut body) = v else {
            return Err(at(
                position,
                "?",
                ApiError::unprocessable("an entry is a mapping"),
            ));
        };
        let Some(Value::String(name)) = body.remove("kind") else {
            return Err(at(
                position,
                "?",
                ApiError::unprocessable("kind is missing"),
            ));
        };
        if let Some(&(kind, apply)) = kinds.iter().find(|(k, _)| *k == name) {
            let mut body = Value::Object(body);
            crate::template::expand_env(&mut body, env).map_err(|e| at(position, kind, e))?;
            if let (Some(base), Some(Value::String(dir))) = (base, body.get_mut("from_dir")) {
                *dir = base.join(&*dir).to_string_lossy().into_owned();
            }
            github.push(Entry {
                position,
                kind,
                apply,
                body,
            });
            continue;
        }
        if let Some((ext_name, kind)) = extensions.iter().find_map(|ext| {
            ext.info()
                .seed_kinds
                .iter()
                .find(|&&k| k == name)
                .map(|&k| (ext.name(), k))
        }) {
            let mut body = Value::Object(body);
            crate::template::expand_env(&mut body, env).map_err(|e| at(position, kind, e))?;
            ext_entries.entry(ext_name).or_default().push(SeedEntry {
                position,
                kind,
                body,
            });
            continue;
        }
        if let Some(disabled) = compiled_extensions
            .iter()
            .find(|info| info.seed_kinds.iter().any(|&k| k == name))
        {
            return Err(at(
                position,
                &name,
                ApiError::unprocessable(format!("extension {:?} is not enabled", disabled.name)),
            ));
        }
        return Err(at(position, &name, ApiError::unprocessable("no such kind")));
    }
    let order = |e: &Entry| {
        kinds
            .iter()
            .position(|(k, _)| *k == e.kind)
            .unwrap_or(usize::MAX)
    };
    github.sort_by_key(order);
    Ok(PreparedSeed {
        github: forks_first(github),
        extensions: ext_entries,
    })
}

#[cfg(test)]
pub(crate) fn prepare(
    values: Vec<Value>,
    kinds: &[(&'static str, KindApply)],
    env: &dyn Fn(&str) -> Option<String>,
    base: Option<&Path>,
) -> Result<Vec<Entry>, ApiError> {
    prepare_with_extensions(values, kinds, &[], &[], env, base).map(|p| p.github)
}

fn full_name(body: &Value) -> Option<String> {
    let owner = body.get("owner")?.as_str()?;
    let name = body.get("name")?.as_str()?;
    Some(format!("{owner}/{name}").to_ascii_lowercase())
}

fn forks_first(entries: Vec<Entry>) -> Vec<Entry> {
    let index: HashMap<(&str, String), usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| Some(((e.kind, full_name(&e.body)?), i)))
        .collect();
    let parent: Vec<Option<usize>> = entries
        .iter()
        .map(|e| {
            let fork_of = e.body.get("fork_of")?.as_str()?.to_ascii_lowercase();
            index.get(&(e.kind, fork_of)).copied()
        })
        .collect();
    let mut placed = vec![false; entries.len()];
    let mut order = Vec::with_capacity(entries.len());
    for i in 0..entries.len() {
        let mut chain = vec![i];
        while let Some(p) = parent[*chain.last().unwrap_or(&i)] {
            if placed[p] || chain.contains(&p) {
                break;
            }
            chain.push(p);
        }
        for j in chain.into_iter().rev() {
            if !placed[j] {
                placed[j] = true;
                order.push(j);
            }
        }
    }
    let mut slots: Vec<Option<Entry>> = entries.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| slots[i].take()).collect()
}

const SEQUENCE_ID_KINDS: [&str; 15] = [
    "deployment",
    "user",
    "org",
    "repository",
    "app",
    "installation",
    "team",
    "pull_request",
    "review",
    "review_thread",
    "check_run",
    "status",
    "release",
    "ruleset",
    "environment",
];

pub(crate) fn given_ids(kind: &str, value: &Value, out: &mut Vec<(&'static str, i64)>) {
    let id = |v: &Value, field: &'static str| v.get(field)?.as_i64().map(|id| (field, id));
    if SEQUENCE_ID_KINDS.contains(&kind) {
        out.extend(id(value, "id"));
    }
    match kind {
        "app" => out.extend(id(value, "bot_id")),
        "review_thread" => out.extend(value.get("comment").and_then(|c| id(c, "id"))),
        "release" => {
            if let Some(assets) = value.get("assets").and_then(Value::as_array) {
                out.extend(assets.iter().filter_map(|a| id(a, "id")));
            }
        }
        _ => {}
    }
}

pub(crate) fn invalid_id(kind: &str, field: &str, message: String) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: kind.to_owned(),
        field: field.to_owned(),
        code: "invalid".to_owned(),
        message: Some(message),
        value: None,
    })
}

pub(crate) fn largest_given_id(
    kind: &str,
    ids: &[(&'static str, i64)],
) -> Result<Option<i64>, ApiError> {
    if let Some(&(field, id)) = ids.iter().find(|(_, id)| *id < 1) {
        return Err(invalid_id(
            kind,
            field,
            format!("{id} is not a positive ID"),
        ));
    }
    if let Some(&(field, id)) = ids.iter().find(|(_, id)| *id == i64::MAX) {
        return Err(invalid_id(
            kind,
            field,
            format!("{id} leaves no ID for the next object"),
        ));
    }
    Ok(ids.iter().map(|&(_, id)| id).max())
}

pub(crate) struct Env<'a> {
    pub git: &'a Git,
    pub clock: &'a Arc<dyn Clock>,
    pub lookup: &'a dyn Fn(&str) -> Option<String>,
}

pub(crate) fn apply(
    tx: &mut TxMut<'_>,
    entries: Vec<Entry>,
    env: &Env<'_>,
) -> Result<(), ApiError> {
    let mut largest = None;
    for e in &entries {
        let mut ids = Vec::new();
        given_ids(e.kind, &e.body, &mut ids);
        largest =
            largest.max(largest_given_id(e.kind, &ids).map_err(|err| at(e.position, e.kind, err))?);
    }
    if let Some(max) = largest {
        tx.table_mut::<Counters>().bump(Sequence::Id, max);
    }
    for e in entries {
        let mut ctx = SeedCtx {
            tx: tx.reborrow(),
            git: env.git,
            clock: env.clock.as_ref(),
            env: env.lookup,
        };
        (e.apply)(&mut ctx, e.body).map_err(|err| at(e.position, e.kind, err))?;
    }
    tx.table_mut::<Counters>().mark_seeded();
    let unmarked: Vec<Token> = tx
        .table::<Tokens>()
        .iter()
        .filter(|t| !t.owner_seeded)
        .map(|t| Token {
            owner_seeded: true,
            ..Token::clone(t)
        })
        .collect();
    let mut tokens = tx.table_mut::<Tokens>();
    for t in unmarked {
        tokens.replace(t)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[expect(clippy::unnecessary_wraps, reason = "a kind returns a Result")]
    fn noop(_: &mut SeedCtx<'_>, _: Value) -> Result<(), ApiError> {
        Ok(())
    }

    const KINDS: [(&str, KindApply); 3] = [("user", noop), ("org", noop), ("repository", noop)];

    fn positions(entries: &[Entry]) -> Vec<usize> {
        entries.iter().map(|e| e.position).collect()
    }

    #[test]
    fn entries_apply_in_kind_order_then_file_order_with_fork_parents_first() {
        // Given
        let values = vec![
            json!({"kind": "repository", "owner": "o", "name": "fork", "fork_of": "O/Parent"}),
            json!({"kind": "org", "login": "o"}),
            json!({"kind": "repository", "owner": "o", "name": "other"}),
            json!({"kind": "user", "login": "a"}),
            json!({"kind": "repository", "owner": "o", "name": "parent"}),
            json!({"kind": "user", "login": "b"}),
        ];
        // When
        let entries = prepare(values, &KINDS, &|_| None, None).unwrap();
        // Then
        assert_eq!(positions(&entries), [4, 6, 2, 5, 1, 3]);
    }

    #[test]
    fn a_fork_chain_and_a_cycle_both_terminate() {
        let values = vec![
            json!({"kind": "repository", "owner": "o", "name": "c", "fork_of": "o/b"}),
            json!({"kind": "repository", "owner": "o", "name": "b", "fork_of": "o/a"}),
            json!({"kind": "repository", "owner": "o", "name": "a"}),
            json!({"kind": "repository", "owner": "o", "name": "x", "fork_of": "o/y"}),
            json!({"kind": "repository", "owner": "o", "name": "y", "fork_of": "o/x"}),
        ];
        let entries = prepare(values, &KINDS, &|_| None, None).unwrap();
        assert_eq!(positions(&entries), [3, 2, 1, 5, 4]);
    }

    #[test]
    fn an_unknown_kind_or_a_missing_variable_fails_with_its_position() {
        let unknown = prepare(
            vec![json!({"kind": "user"}), json!({"kind": "nope"})],
            &KINDS,
            &|_| None,
            None,
        );
        let e = unknown.err().unwrap();
        assert_eq!(e.status, 422);
        assert!(e.message.starts_with("seed entry 2 "), "{}", e.message);
        let missing = prepare(
            vec![json!({"kind": "user", "login": "{{env \"NOPE\"}}"})],
            &KINDS,
            &|_| None,
            None,
        );
        assert!(missing.err().unwrap().message.starts_with("seed entry 1 "));
    }

    #[test]
    fn given_ids_are_the_fields_that_take_a_store_id() {
        let body = json!({"id": 5, "assets": [{"id": 9}], "comment": {"id": 13}, "app": 3,
                          "bot_id": 11, "labels": [{"id": 1}], "conditions": {"id": 2},
                          "rules": [{"parameters": {"id": 4}}], "x": {"id": "7"}});
        let cases: [(&str, &[(&str, i64)]); 4] = [
            ("release", &[("id", 5), ("id", 9)]),
            ("app", &[("bot_id", 11), ("id", 5)]),
            ("review_thread", &[("id", 5), ("id", 13)]),
            ("org_membership", &[]),
        ];
        for (kind, want) in cases {
            let mut ids = Vec::new();
            given_ids(kind, &body, &mut ids);
            ids.sort_unstable();
            assert_eq!(ids, want, "{kind}");
        }
    }
    #[test]
    fn yaml_and_json_seeds_parse_to_the_same_entries() {
        let yaml = parse(Path::new("s.yaml"), "- kind: user\n  login: a\n  id: 7\n").unwrap();
        let json = parse(
            Path::new("s.json"),
            r#"[{"kind": "user", "login": "a", "id": 7}]"#,
        )
        .unwrap();
        assert_eq!(yaml, json);
        assert_eq!(
            parse(Path::new("s.yaml"), "kind: user").unwrap_err().status,
            422
        );
    }

    #[test]
    fn a_seed_kind_of_a_compiled_but_disabled_extension_fails_with_422() {
        // Given a compiled extension named "aikido" that is not in the enabled list
        let compiled = [hubdouble_ext::ExtensionInfo {
            name: "aikido",
            description: "aikido",
            default_port: 8001,
            seed_kinds: &["aikido_code_repo"],
            operations: &[],
            expose_health_probes: true,
        }];

        // When preparing a seed that includes aikido_code_repo with no enabled extensions
        let err = prepare_with_extensions(
            vec![json!({"kind": "aikido_code_repo", "name": "app"})],
            &KINDS,
            &[],
            &compiled,
            &|_| None,
            None,
        )
        .err()
        .unwrap();

        // Then prepare rejects it with 422 and names the entry and disabled extension
        assert_eq!(err.status, 422);
        assert!(err.message.contains("aikido"), "{}", err.message);
        assert!(err.message.starts_with("seed entry 1 "), "{}", err.message);
    }
}
