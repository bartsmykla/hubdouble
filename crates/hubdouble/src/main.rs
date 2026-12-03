use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::process::ExitCode;
use std::sync::Arc;

use hubdouble_ext::resolve_extensions;
use hubdouble_model::SystemClock;
use hubdouble_rest::Registry;
use hubdouble_server::{Registries, Server, config_from_env};
use mimalloc::MiMalloc;

#[global_allocator]
static ALLOCATOR: MiMalloc = MiMalloc;

const USAGE: &str = "usage: hubdouble [serve]\n       hubdouble coverage [--missing] [--inventory <rest-routes.txt>]\n       hubdouble extensions\n";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        None | Some("serve") if args.len() <= 1 => serve(),
        Some("coverage") => coverage(&args[1..]),
        Some("extensions") if args.len() == 1 => list_extensions(),
        Some("help" | "-h" | "--help") => write_out(USAGE).map(|()| true),
        _ => Err(format!("unknown arguments {args:?}\n{USAGE}")),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("hubdouble: {e}");
            ExitCode::FAILURE
        }
    }
}

fn serve() -> Result<bool, String> {
    let env = |name: &str| std::env::var(name).ok();
    let config = config_from_env(&env).map_err(|e| e.to_string())?;
    let catalog = hubdouble_extensions::catalog();
    let resolved = resolve_extensions(&catalog, config.addr, config.max_body_bytes, &env)
        .map_err(|e| e.to_string())?;
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    if let Some(n) = config.workers {
        runtime.worker_threads(n);
    }
    let runtime = runtime.enable_all().build().map_err(|e| e.to_string())?;
    runtime.block_on(async {
        let registries = Registries::new(hubdouble_api::register_all);
        let server = Server::start_with_extensions(
            config,
            Arc::new(SystemClock),
            &env,
            registries,
            &catalog,
            resolved,
        )
        .map_err(|e| e.to_string())?;
        let listeners = server.bind_all().await.map_err(|e| e.to_string())?;
        if let Ok(addr) = listeners.github.local_addr() {
            eprintln!("hubdouble: listening on {addr}");
        }
        for (name, listener) in &listeners.extensions {
            if let Ok(addr) = listener.local_addr() {
                eprintln!("hubdouble: extension {name} listening on {addr}");
            }
        }
        server.serve_all(listeners, shutdown_signal()).await;
        Ok(true)
    })
}

fn list_extensions() -> Result<bool, String> {
    let catalog = hubdouble_extensions::catalog();
    let mut out = String::new();
    if catalog.is_empty() {
        out.push_str("extensions: none compiled\n");
    } else {
        let _ = writeln!(out, "extensions: {} compiled", catalog.len());
        for factory in &catalog {
            let info = factory.info();
            let _ = writeln!(
                out,
                "  {} (default port {}): {}",
                info.name, info.default_port, info.description
            );
            let _ = writeln!(out, "    seed kinds: {}", info.seed_kinds.join(", "));
            let _ = writeln!(out, "    operations: {}", info.operations.join(", "));
        }
    }
    write_out(&out)?;
    Ok(true)
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn coverage(args: &[String]) -> Result<bool, String> {
    let (missing_list, args) = match args {
        [flag, rest @ ..] if flag == "--missing" => (true, rest),
        _ => (false, args),
    };
    let inventory = match args {
        [] => None,
        [flag, path] if flag == "--inventory" => Some(path),
        _ => return Err(USAGE.to_owned()),
    };
    let registries = Registries::new(hubdouble_api::register_all);
    let rest = &registries.rest;
    let mut report = table_report(rest);
    if missing_list {
        report.push_str(&missing_report(rest));
    }
    let mut complete = true;
    if let Some(path) = inventory {
        let text = std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        let (lines, missing) = inventory_report(rest, &text)?;
        complete = missing == 0;
        report.push_str(&lines);
    }
    write_out(&report)?;
    Ok(complete)
}

fn table_report(rest: &Registry) -> String {
    let mut by_category: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    let (mut registered, mut total, mut extras) = (0, 0, 0);
    for op in rest.operations() {
        if op.extra {
            extras += usize::from(op.registered);
            continue;
        }
        let entry = by_category.entry(op.category).or_default();
        entry.1 += 1;
        total += 1;
        if op.registered {
            entry.0 += 1;
            registered += 1;
        }
    }
    let mut out = format!(
        "operations: {registered} of {total} registered ({})\n",
        percent(registered, total)
    );
    for (category, (done, all)) in by_category {
        let _ = writeln!(out, "  {category}: {done}/{all}");
    }
    let _ = writeln!(out, "extra routes: {extras}");
    out
}

fn missing_report(rest: &Registry) -> String {
    let mut by_category: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for op in rest.operations().filter(|op| !op.extra && !op.registered) {
        by_category
            .entry(op.category)
            .or_default()
            .push(op.operation_id);
    }
    let mut out = String::from("missing:\n");
    for (category, mut ids) in by_category {
        ids.sort_unstable();
        let _ = writeln!(out, "  {category}:");
        for id in ids {
            let _ = writeln!(out, "    {id}");
        }
    }
    out
}

fn inventory_report(rest: &Registry, text: &str) -> Result<(String, usize), String> {
    let mut lines = String::new();
    let (mut total, mut missing) = (0, 0);
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let Some((method, template)) = line.split_once(' ') else {
            return Err(format!("inventory line {line:?} is not \"METHOD /path\""));
        };
        let method = method
            .parse::<http::Method>()
            .map_err(|e| format!("{line:?}: {e}"))?;
        total += 1;
        if method == http::Method::POST && template.trim() == "/graphql" {
            continue;
        }
        let route = rest.route(&method, &sample_path(template.trim()));
        match route {
            Some(r) if r.entry.is_some() => {}
            Some(r) => {
                missing += 1;
                let _ = writeln!(lines, "  missing {line} ({})", r.operation_id);
            }
            None => {
                missing += 1;
                let _ = writeln!(lines, "  missing {line} (no operation)");
            }
        }
    }
    let head = format!(
        "inventory: {} of {total} routes registered ({})\n",
        total - missing,
        percent(total - missing, total)
    );
    Ok((head + &lines, missing))
}

fn sample_path(template: &str) -> String {
    template
        .split('/')
        .map(|s| {
            if s.starts_with('{') && s.ends_with('}') {
                "sample"
            } else {
                s
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn percent(part: usize, all: usize) -> String {
    let tenths = (part * 1000).checked_div(all).unwrap_or(0);
    format!("{}.{}%", tenths / 10, tenths % 10)
}

fn write_out(text: &str) -> Result<(), String> {
    io::stdout()
        .lock()
        .write_all(text.as_bytes())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_inventory_is_fully_served() {
        // Given
        let registries = Registries::new(hubdouble_api::register_all);
        let inventory = include_str!("../../../docs/inventory/rest-routes.txt");

        // When
        let (report, missing) = inventory_report(&registries.rest, inventory).unwrap();

        // Then
        assert_eq!(missing, 0, "{report}");
    }

    #[test]
    fn the_committed_coverage_report_is_current() {
        // Given the missing list that `hubdouble coverage --missing` prints for this build
        let rest = Registries::new(hubdouble_api::register_all).rest;
        let report = missing_report(&rest);

        // When it is compared with docs/coverage.txt, which CI's ratchet reads from both sides
        let committed = include_str!("../../../docs/coverage.txt");

        // Then they are the same, so the committed list of missing operations is never stale
        assert_eq!(committed, report, "run `mise run gen`");
    }

    #[test]
    fn a_missing_operation_is_listed_under_its_category() {
        // Given a registry with nothing registered
        let rest = Registry::new();

        // When the missing operations are listed
        let report = missing_report(&rest);

        // Then every unregistered operation of the pinned bundle appears under its category
        assert!(
            report.contains("\n  rate-limit:\n    rate-limit/get\n"),
            "{report}"
        );
        assert_eq!(
            report.lines().filter(|l| l.starts_with("    ")).count(),
            1281
        );
    }

    #[test]
    fn an_unregistered_route_is_missing() {
        // Given
        let registries = Registries::new(hubdouble_api::register_all);

        // When
        let (_, missing) =
            inventory_report(&registries.rest, "GET /classrooms\nPOST /graphql\n").unwrap();

        // Then
        assert_eq!(missing, 1);
    }
}
