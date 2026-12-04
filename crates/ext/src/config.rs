use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;

use crate::error::ExtError;
use crate::extension::{EnvLookup, ExtensionFactory};

/// Static metadata describing a compiled extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtensionInfo {
    pub name: &'static str,
    pub description: &'static str,
    pub default_port: u16,
    pub seed_kinds: &'static [&'static str],
    pub operations: &'static [&'static str],
    pub expose_health_probes: bool,
}

/// Live readiness state of an enabled extension, reflected in `/readyz`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Readiness {
    Ready,
    NotReady { reason: String },
}

/// Parsed runtime configuration common to every enabled extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtConfig {
    pub name: &'static str,
    pub addr: SocketAddr,
    pub base_url: String,
    pub seed: Option<PathBuf>,
    pub max_body_bytes: usize,
}

/// Parses `:port` (bound on `0.0.0.0`) or `ip:port`.
#[must_use]
pub fn parse_addr(v: &str) -> Option<SocketAddr> {
    let v = v.trim();
    match v.strip_prefix(':') {
        Some(port) => Some(SocketAddr::from((
            Ipv4Addr::UNSPECIFIED,
            port.parse::<u16>().ok()?,
        ))),
        None => v.parse().ok(),
    }
}

/// Returns the environment variable prefix `HUBDOUBLE_EXT_<UPPER_NAME>` for `name`.
#[must_use]
pub fn env_prefix(name: &str) -> String {
    let upper: String = name
        .chars()
        .map(|c| {
            if c == '-' {
                '_'
            } else {
                c.to_ascii_uppercase()
            }
        })
        .collect();
    format!("HUBDOUBLE_EXT_{upper}")
}

/// One enabled extension paired with its validated runtime configuration.
pub struct ResolvedExtension {
    pub factory: Arc<dyn ExtensionFactory>,
    pub config: ExtConfig,
}

/// Resolves enabled extensions and validates their common environment configuration.
///
/// When `HUBDOUBLE_EXTENSIONS` is set, only the named extensions are enabled (`none` disables all).
/// When `HUBDOUBLE_EXTENSIONS` is unset or blank, any compiled extension with
/// `HUBDOUBLE_EXT_<NAME>_ADDR` set is enabled.
///
/// # Errors
///
/// [`ExtError`] on unknown or duplicate extension names, malformed addresses or URLs, or
/// colliding non-zero listener addresses across GitHub and enabled extensions.
pub fn resolve_extensions(
    factories: &[Arc<dyn ExtensionFactory>],
    github_addr: SocketAddr,
    max_body_bytes: usize,
    env: &EnvLookup<'_>,
) -> Result<Vec<ResolvedExtension>, ExtError> {
    let get = |name: &str| env(name).filter(|v| !v.trim().is_empty());
    let selected = select_factories(factories, &get)?;

    let mut used_addrs: Vec<(SocketAddr, String)> = Vec::new();
    if github_addr.port() != 0 {
        used_addrs.push((github_addr, "github".to_owned()));
    }

    let mut out = Vec::with_capacity(selected.len());
    for factory in selected {
        let config =
            parse_extension_config(&factory.info(), max_body_bytes, &get, &mut used_addrs)?;
        out.push(ResolvedExtension { factory, config });
    }
    Ok(out)
}

fn select_factories(
    factories: &[Arc<dyn ExtensionFactory>],
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<Arc<dyn ExtensionFactory>>, ExtError> {
    match get("HUBDOUBLE_EXTENSIONS") {
        Some(list) if list.trim().eq_ignore_ascii_case("none") => Ok(Vec::new()),
        Some(list) => {
            let mut seen = HashSet::new();
            let mut chosen = Vec::new();
            for raw in list.split(',') {
                let name = raw.trim();
                if name.is_empty() {
                    return Err(ExtError::Config {
                        extension: "core",
                        name: "HUBDOUBLE_EXTENSIONS".to_owned(),
                        value: list,
                        reason: "empty extension name in comma-separated list",
                    });
                }
                let factory = factories
                    .iter()
                    .find(|f| f.info().name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| ExtError::UnknownExtension(name.to_owned()))?;
                let canonical = factory.info().name;
                if !seen.insert(canonical) {
                    return Err(ExtError::DuplicateExtension(canonical.to_owned()));
                }
                chosen.push(Arc::clone(factory));
            }
            Ok(chosen)
        }
        None => Ok(factories
            .iter()
            .filter(|f| {
                let addr_var = format!("{}_ADDR", env_prefix(f.info().name));
                get(&addr_var).is_some()
            })
            .cloned()
            .collect()),
    }
}

fn parse_extension_config(
    info: &ExtensionInfo,
    max_body_bytes: usize,
    get: &dyn Fn(&str) -> Option<String>,
    used_addrs: &mut Vec<(SocketAddr, String)>,
) -> Result<ExtConfig, ExtError> {
    let prefix = env_prefix(info.name);
    let addr_var = format!("{prefix}_ADDR");
    let addr = match get(&addr_var) {
        Some(v) => parse_addr(&v).ok_or_else(|| ExtError::Config {
            extension: info.name,
            name: addr_var.clone(),
            value: v,
            reason: "expected :port or ip:port",
        })?,
        None => SocketAddr::from((Ipv4Addr::UNSPECIFIED, info.default_port)),
    };

    if addr.port() != 0 {
        if let Some((_, first)) = used_addrs
            .iter()
            .find(|(existing, _)| addrs_overlap(*existing, addr))
        {
            return Err(ExtError::DuplicateAddr {
                addr,
                first: first.clone(),
                second: info.name.to_owned(),
            });
        }
        used_addrs.push((addr, info.name.to_owned()));
    }

    let base_var = format!("{prefix}_BASE_URL");
    let base_url = match get(&base_var) {
        Some(v) => {
            let trimmed = v.trim().trim_end_matches('/');
            let valid_origin = trimmed.parse::<http::Uri>().is_ok_and(|uri| {
                matches!(uri.scheme_str(), Some("http" | "https"))
                    && uri.authority().is_some_and(|a| !a.host().is_empty())
                    && matches!(uri.path(), "" | "/")
                    && uri.query().is_none()
            }) && !trimmed.contains('#');
            if valid_origin {
                trimmed.to_owned()
            } else {
                return Err(ExtError::Config {
                    extension: info.name,
                    name: base_var,
                    value: v,
                    reason: "expected an http:// or https:// origin with no path or query",
                });
            }
        }
        None => format!("http://localhost:{}", addr.port()),
    };

    let seed_var = format!("{prefix}_SEED");
    let seed = get(&seed_var).map(|v| PathBuf::from(v.trim()));

    Ok(ExtConfig {
        name: info.name,
        addr,
        base_url,
        seed,
        max_body_bytes,
    })
}

fn addrs_overlap(a: SocketAddr, b: SocketAddr) -> bool {
    if a.port() == 0 || a.port() != b.port() {
        return false;
    }
    match (a.ip(), b.ip()) {
        (IpAddr::V4(x), IpAddr::V4(y)) => x == y || x.is_unspecified() || y.is_unspecified(),
        (IpAddr::V6(x), IpAddr::V6(y)) => x == y || x.is_unspecified() || y.is_unspecified(),
        (IpAddr::V4(_), IpAddr::V6(v6)) | (IpAddr::V6(v6), IpAddr::V4(_)) => v6.is_unspecified(),
    }
}
