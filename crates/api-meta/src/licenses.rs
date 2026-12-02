mod detect;
mod file;
#[cfg(test)]
mod tests;

use std::sync::LazyLock;

use hubdouble_model::ApiError;
use hubdouble_rest::{Ctx, Reply};
use serde::{Deserialize, Serialize};

pub(crate) use file::for_repo;

pub(crate) fn key_of(text: &str) -> Option<&'static str> {
    detect::license_of(text).map(|license| license.key.as_str())
}

const DOCS: &str = "https://docs.github.com/rest/licenses/licenses#get-a-license";
const NOT_FEATURED: [&str; 7] = ["false", "FALSE", "0", "f", "F", "off", "OFF"];

macro_rules! bodies {
    ($($key:literal),* $(,)?) => {
        [$(($key, include_str!(concat!("../data/licenses/", $key, ".txt")))),*]
    };
}

const BODIES: [(&str, &str); 47] = bodies![
    "0bsd",
    "afl-3.0",
    "agpl-3.0",
    "apache-2.0",
    "artistic-2.0",
    "blueoak-1.0.0",
    "bsd-2-clause",
    "bsd-2-clause-patent",
    "bsd-3-clause",
    "bsd-3-clause-clear",
    "bsd-4-clause",
    "bsl-1.0",
    "cc-by-4.0",
    "cc-by-sa-4.0",
    "cc0-1.0",
    "cecill-2.1",
    "cern-ohl-p-2.0",
    "cern-ohl-s-2.0",
    "cern-ohl-w-2.0",
    "ecl-2.0",
    "epl-1.0",
    "epl-2.0",
    "eupl-1.1",
    "eupl-1.2",
    "gfdl-1.3",
    "gpl-2.0",
    "gpl-3.0",
    "isc",
    "lgpl-2.1",
    "lgpl-3.0",
    "lppl-1.3c",
    "mit",
    "mit-0",
    "mpl-2.0",
    "ms-pl",
    "ms-rl",
    "mulanpsl-2.0",
    "ncsa",
    "odbl-1.0",
    "ofl-1.1",
    "osl-3.0",
    "postgresql",
    "unlicense",
    "upl-1.0",
    "vim",
    "wtfpl",
    "zlib",
];

#[derive(Deserialize)]
pub(crate) struct License {
    pub(crate) key: String,
    name: String,
    spdx_id: String,
    node_id: String,
    html_url: String,
    description: String,
    implementation: String,
    permissions: Vec<String>,
    conditions: Vec<String>,
    limitations: Vec<String>,
    featured: bool,
    listed: bool,
    #[serde(skip)]
    pub(crate) body: &'static str,
}

/// The licenses that GitHub knows, in key order, each with the text that GitHub serves.
pub(crate) static LICENSES: LazyLock<Vec<License>> = LazyLock::new(|| {
    let mut known: Vec<License> =
        serde_json::from_str(include_str!("../data/licenses.json")).unwrap_or_default();
    for license in &mut known {
        if let Some((_, body)) = BODIES.iter().find(|(key, _)| *key == license.key) {
            license.body = body;
        }
    }
    known
});

#[derive(Serialize)]
pub(crate) struct Simple<'a> {
    key: &'a str,
    name: &'a str,
    spdx_id: &'a str,
    url: Option<String>,
    node_id: &'a str,
}

#[derive(Serialize)]
struct Full<'a> {
    #[serde(flatten)]
    simple: Simple<'a>,
    html_url: &'a str,
    description: &'a str,
    implementation: &'a str,
    permissions: &'a [String],
    conditions: &'a [String],
    limitations: &'a [String],
    body: &'a str,
    featured: bool,
}

impl License {
    pub(crate) fn simple(&self, ctx: &Ctx<'_>) -> Simple<'_> {
        Simple {
            key: &self.key,
            name: &self.name,
            spdx_id: &self.spdx_id,
            url: Some(format!("{}/licenses/{}", ctx.urls().api, self.key)),
            node_id: &self.node_id,
        }
    }
}

impl Simple<'static> {
    /// The license of a file that matches no known license text.
    pub(crate) const OTHER: Simple<'static> = Simple {
        key: "other",
        name: "Other",
        spdx_id: "NOASSERTION",
        url: None,
        node_id: "MDc6TGljZW5zZTA=",
    };
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let featured = match ctx.query().get("featured") {
        None | Some("") => None,
        Some(value) => Some(!NOT_FEATURED.contains(&value)),
    };
    let listed: Vec<&License> = LICENSES
        .iter()
        .filter(|license| license.listed && featured.is_none_or(|f| f == license.featured))
        .collect();
    ctx.page(&listed, |license| license.simple(ctx))
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let key = ctx.param("license")?;
    let license = LICENSES
        .iter()
        .find(|license| license.key.eq_ignore_ascii_case(key))
        .ok_or_else(|| ApiError::not_found().with_docs(DOCS))?;
    Reply::json(&Full {
        simple: license.simple(ctx),
        html_url: &license.html_url,
        description: &license.description,
        implementation: &license.implementation,
        permissions: &license.permissions,
        conditions: &license.conditions,
        limitations: &license.limitations,
        body: license.body,
        featured: license.featured,
    })
}
