use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

mod access_pin;
mod graphql_pin;
mod inventory;
mod permissions_table;
mod ratchet;
mod smoke_kind;

const BUNDLE: &str = "spec/openapi/api.github.com.json";
const OUTPUT: &str = "crates/spec/src/ops_gen.rs";
const GRAPHQL_SCHEMA: &str = "spec/graphql/schema.graphql";
const COVERAGE: &str = "docs/coverage.txt";
const SLASH_PARAMS: [&str; 6] = ["ref", "path", "branch", "basehead", "tag", "tree_sha"];
const METHODS: [(&str, &str); 5] = [
    ("get", "Get"),
    ("post", "Post"),
    ("put", "Put"),
    ("patch", "Patch"),
    ("delete", "Delete"),
];

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [task] if task == "gen" => generate(&root()),
        [task, rest @ ..] if task == "inventory" => inventory::run(&root(), rest),
        [task, rest @ ..] if task == "coverage-ratchet" => ratchet::run(&root(), rest),
        [task, rest @ ..] if task == "access-pin" => {
            access_pin::run(&root(), rest, &|name| std::env::var(name).ok())
        }
        [task] if task == "smoke-kind" => smoke_kind::run(&root()),
        [task] if task == "graphql-pin" => {
            graphql_pin::run(&root(), &|name| std::env::var(name).ok())
        }
        _ => Err(
            "usage: xtask gen | xtask inventory --client <path> [--names <file>] [--check] | xtask coverage-ratchet <base revision> | xtask access-pin <github/docs commit> | xtask smoke-kind | xtask graphql-pin"
                .into(),
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

struct Op {
    id: String,
    method: usize,
    path: String,
    category: String,
    subcategory: String,
    docs: String,
    classic: String,
    tokens: [bool; 3],
    public_read: bool,
}

#[derive(Default)]
struct Node {
    literals: BTreeMap<String, usize>,
    param: Option<usize>,
    rest: Option<usize>,
    ops: Vec<(usize, usize)>,
}

fn generate(root: &Path) -> Result<(), Box<dyn Error>> {
    let bundle: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join(BUNDLE))?)?;
    let access = permissions_table::load(root)?;
    let mut ops = operations(&bundle)?;
    for op in &mut ops {
        let documented = access.get(&permissions_table::route(op));
        op.tokens = permissions_table::tokens(documented);
        op.public_read = permissions_table::public_read(documented);
    }
    let nodes = tree(&ops)?;
    std::fs::write(root.join(OUTPUT), render(&ops, &nodes)?)?;
    eprintln!(
        "xtask: wrote {OUTPUT}: {} operations, {} nodes",
        ops.len(),
        nodes.len()
    );
    permissions_table::write(root, &ops, &access)?;
    write_graphql_schema(root)?;
    write_coverage(root)
}

fn write_coverage(root: &Path) -> Result<(), Box<dyn Error>> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let out = std::process::Command::new(cargo)
        .current_dir(root)
        .args([
            "run",
            "--quiet",
            "--locked",
            "-p",
            "hubdouble",
            "--",
            "coverage",
            "--missing",
        ])
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "hubdouble coverage failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    let report = String::from_utf8(out.stdout)?;
    let list = report
        .find("\nmissing:\n")
        .map(|at| &report[at + 1..])
        .ok_or("hubdouble coverage printed no missing list")?;
    std::fs::write(root.join(COVERAGE), list)?;
    eprintln!("xtask: wrote {COVERAGE}");
    Ok(())
}

fn write_graphql_schema(root: &Path) -> Result<(), Box<dyn Error>> {
    let introspection = std::fs::read_to_string(root.join(graphql_pin::INTROSPECTION))?;
    let extra = std::fs::read_to_string(root.join(graphql_pin::EXTRA))?;
    let sdl = hubdouble_gql::schema_sdl(&introspection, &extra)?;
    std::fs::write(root.join(GRAPHQL_SCHEMA), sdl)?;
    eprintln!("xtask: wrote {GRAPHQL_SCHEMA}");
    Ok(())
}

fn operations(bundle: &serde_json::Value) -> Result<Vec<Op>, Box<dyn Error>> {
    let paths = bundle["paths"]
        .as_object()
        .ok_or("the bundle has no paths")?;
    let mut ops = Vec::new();
    for (path, item) in paths {
        for (method, (key, _)) in METHODS.iter().enumerate() {
            let Some(op) = item.get(*key) else { continue };
            let id = op["operationId"]
                .as_str()
                .ok_or_else(|| format!("{key} {path} has no operationId"))?;
            let text = |field: &str| {
                op["x-github"][field]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            };
            ops.push(Op {
                id: id.to_owned(),
                method,
                path: path.clone(),
                category: text("category"),
                subcategory: text("subcategory"),
                docs: op["externalDocs"]["url"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                classic: permissions_table::classic(op["description"].as_str().unwrap_or_default()),
                tokens: [true; 3],
                public_read: true,
            });
        }
    }
    ops.sort_by(|a, b| (&a.path, a.method).cmp(&(&b.path, b.method)));
    Ok(ops)
}

fn tree(ops: &[Op]) -> Result<Vec<Node>, Box<dyn Error>> {
    let mut nodes = vec![Node::default()];
    for (index, op) in ops.iter().enumerate() {
        let mut at = 0;
        for segment in op.path.trim_start_matches('/').split('/') {
            let next = nodes.len();
            let child = match segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                Some(name) if SLASH_PARAMS.contains(&name) => nodes[at].rest.get_or_insert(next),
                Some(_) => nodes[at].param.get_or_insert(next),
                None => nodes[at].literals.entry(segment.to_owned()).or_insert(next),
            };
            let child = *child;
            if child == next {
                nodes.push(Node::default());
            }
            at = child;
        }
        if nodes[at].ops.iter().any(|(m, _)| *m == op.method) {
            return Err(
                format!("two operations share {} {}", METHODS[op.method].0, op.path).into(),
            );
        }
        nodes[at].ops.push((op.method, index));
    }
    Ok(nodes)
}

fn params(path: &str) -> Vec<&str> {
    path.split('/')
        .filter_map(|s| s.strip_prefix('{').and_then(|s| s.strip_suffix('}')))
        .collect()
}

fn render(ops: &[Op], nodes: &[Node]) -> Result<String, Box<dyn Error>> {
    let index = |i: Option<usize>| i.map_or_else(|| "NONE".to_owned(), |i| i.to_string());
    let mut out = String::new();
    writeln!(
        out,
        "// Generated by `cargo xtask gen` from {BUNDLE}. Do not edit."
    )?;
    writeln!(out)?;
    writeln!(out, "use crate::{{Method, Node, NONE, Operation, Tokens}};")?;
    writeln!(out)?;
    writeln!(out, "pub static OPERATIONS: [Operation; {}] = [", ops.len())?;
    for op in ops {
        let [installation, user_to_server, fine_grained] = op.tokens;
        writeln!(
            out,
            "    Operation {{ id: {:?}, method: Method::{}, path: {:?}, params: &{:?}, category: {:?}, subcategory: {:?}, docs: {:?}, tokens: Tokens {{ installation: {installation}, user_to_server: {user_to_server}, fine_grained: {fine_grained} }}, public_read: {} }},",
            op.id,
            METHODS[op.method].1,
            op.path,
            params(&op.path),
            op.category,
            op.subcategory,
            op.docs,
            op.public_read
        )?;
    }
    writeln!(out, "];")?;
    writeln!(out)?;
    writeln!(out, "pub static NODES: [Node; {}] = [", nodes.len())?;
    for node in nodes {
        let literals: Vec<String> = node
            .literals
            .iter()
            .map(|(s, i)| format!("({s:?}, {i})"))
            .collect();
        let node_ops: Vec<String> = node
            .ops
            .iter()
            .map(|(m, i)| format!("(Method::{}, {i})", METHODS[*m].1))
            .collect();
        writeln!(
            out,
            "    Node {{ literals: &[{}], param: {}, rest: {}, ops: &[{}] }},",
            literals.join(", "),
            index(node.param),
            index(node.rest),
            node_ops.join(", ")
        )?;
    }
    writeln!(out, "];")?;
    Ok(out)
}
