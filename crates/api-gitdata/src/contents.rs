mod readme;
mod submodules;
mod write;

use std::sync::Arc;

use hubdouble_git::{EntryMode, Git, ObjectData, ObjectId, ObjectKind, TreeEntry};
use hubdouble_model::{ApiError, FieldError};
use hubdouble_render::Urls;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::Tx;
use serde::Serialize;

pub(crate) use self::readme::{get_readme, get_readme_in_directory};
use self::submodules::SubmoduleUrls;
pub(crate) use self::write::{create_or_update_file, delete_file};
use crate::common::{Links, accepted_type, accepts, commit_or_prefix, typed_reply, wrapped_base64};

const MAX_SYMLINKS: usize = 40;
const MAX_DIRECTORY_ENTRIES: usize = 1_000;
const MAX_INLINE_BYTES: usize = 1024 * 1024;
const MAX_FILE_BYTES: usize = 100 * 1024 * 1024;

#[derive(Serialize)]
struct ContentLinks {
    #[serde(rename = "self")]
    own: String,
    git: Option<String>,
    html: Option<String>,
}

#[derive(Serialize)]
struct Content {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding: Option<&'static str>,
    size: usize,
    name: String,
    path: String,
    #[serde(rename = "content", skip_serializing_if = "Option::is_none")]
    data: Option<String>,
    sha: ObjectId,
    url: String,
    git_url: Option<String>,
    html_url: Option<String>,
    download_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    submodule_git_url: Option<String>,
    #[serde(rename = "_links")]
    links: ContentLinks,
}

#[derive(Serialize)]
struct Directory {
    #[serde(flatten)]
    content: Content,
    entries: Vec<Content>,
}

struct At<'a> {
    links: &'a Links,
    urls: &'a Urls,
    reference: &'a str,
    lists_submodule_type: bool,
}

pub(crate) const API_KEPT: &[u8] = b"~()=,@[];'$";
const DOWNLOAD_KEPT: &[u8] = b"()+[];'#}";
const URL_REF_KEPT: &[u8] = b"~()=,@[];'$&";
const HTML_REF_KEPT: &[u8] = b"~()=,@;'$+#&";
const DOWNLOAD_REF_KEPT: &[u8] = b"()'";

pub(crate) fn escaped_path(path: &str, kept: &[u8]) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_./".contains(&byte) || kept.contains(&byte) {
            out.push(char::from(byte));
        } else {
            let hex = b"0123456789ABCDEF";
            out.push('%');
            out.push(char::from(hex[usize::from(byte >> 4)]));
            out.push(char::from(hex[usize::from(byte & 0x0f)]));
        }
    }
    out
}

impl At<'_> {
    fn self_url(&self, path: &str) -> String {
        format!(
            "{}/contents/{}?ref={}",
            self.links.api,
            escaped_path(path, API_KEPT),
            escaped_path(self.reference, URL_REF_KEPT)
        )
    }

    fn content(
        &self,
        kind: &'static str,
        path: &str,
        sha: ObjectId,
        object: ObjectKind,
        size: usize,
        content: Option<(&'static str, String)>,
    ) -> Content {
        let name = path.rsplit('/').next().unwrap_or(path).to_owned();
        let own = self.self_url(path);
        let view = if kind == "dir" { "tree" } else { "blob" };
        let escaped = escaped_path(path, API_KEPT);
        let html = format!(
            "{}/{view}/{}/{escaped}",
            self.links.web,
            escaped_path(self.reference, HTML_REF_KEPT)
        );
        let git = Some(self.links.object(object, sha));
        let (encoding, data) = content.map_or((None, None), |(encoding, data)| {
            (Some(encoding), Some(data))
        });
        Content {
            kind,
            encoding,
            size,
            name,
            path: path.to_owned(),
            data,
            sha,
            url: own.clone(),
            git_url: git.clone(),
            html_url: Some(html.clone()),
            download_url: (kind == "file").then(|| {
                format!(
                    "{}/raw/{}/{}",
                    self.links.web,
                    escaped_path(self.reference, DOWNLOAD_REF_KEPT),
                    escaped_path(path, DOWNLOAD_KEPT)
                )
            }),
            submodule_git_url: None,
            links: ContentLinks {
                own,
                git,
                html: Some(html),
            },
        }
    }

    fn submodule(&self, path: &str, sha: ObjectId, url: Option<&str>, listed: bool) -> Content {
        let own = self.self_url(path);
        let (git, html) = url
            .and_then(|url| submodules::github_repository(url, &self.links.web, &self.urls.web))
            .map_or((None, None), |repo| {
                (
                    Some(format!("{}/repos/{repo}/git/trees/{sha}", self.urls.api)),
                    Some(format!("{}/{repo}/tree/{sha}", self.urls.web)),
                )
            });
        Content {
            kind: if listed && !self.lists_submodule_type {
                "file"
            } else {
                "submodule"
            },
            encoding: None,
            size: 0,
            name: path.rsplit('/').next().unwrap_or(path).to_owned(),
            path: path.to_owned(),
            data: None,
            sha,
            url: own.clone(),
            git_url: git.clone(),
            html_url: html.clone(),
            download_url: None,
            submodule_git_url: url.filter(|_| !listed).map(str::to_owned),
            links: ContentLinks { own, git, html },
        }
    }
}

#[derive(Serialize)]
struct Symlink {
    #[serde(flatten)]
    content: Content,
    target: String,
}

struct ContentTree<'a> {
    git: &'a Git,
    tx: &'a Tx,
    repo: i64,
    root: ObjectId,
}

impl ContentTree<'_> {
    fn entry(&self, path: &str) -> Option<(EntryMode, ObjectId)> {
        let mut found = (EntryMode::Tree, self.root);
        for name in path.split('/').filter(|part| !part.is_empty()) {
            if found.0 != EntryMode::Tree {
                return None;
            }
            let ObjectData::Tree(entries) = self.git.object(self.tx, self.repo, found.1).ok()?.data
            else {
                return None;
            };
            let entry = entries.iter().find(|entry| entry.name == name)?;
            found = (entry.mode, entry.id);
        }
        Some(found)
    }

    fn file_target(&self, link: &str, target: &[u8]) -> Option<(ObjectId, Arc<[u8]>)> {
        let mut path = target_path(link, target)?;
        for _ in 0..MAX_SYMLINKS {
            let (mode, id) = self.entry(&path)?;
            if !matches!(
                mode,
                EntryMode::File | EntryMode::Executable | EntryMode::Symlink
            ) {
                return None;
            }
            let ObjectData::Blob(data) = self.git.object(self.tx, self.repo, id).ok()?.data else {
                return None;
            };
            if mode != EntryMode::Symlink {
                return Some((id, data));
            }
            path = target_path(&path, &data)?;
        }
        None
    }

    fn submodule_urls(&self) -> Option<SubmoduleUrls> {
        let (mode, id) = self.entry(".gitmodules")?;
        if !matches!(mode, EntryMode::File | EntryMode::Executable) {
            return None;
        }
        let ObjectData::Blob(bytes) = self.git.object(self.tx, self.repo, id).ok()?.data else {
            return None;
        };
        submodules::parse(&bytes)
    }
}

fn target_path(link: &str, target: &[u8]) -> Option<String> {
    let target = std::str::from_utf8(target).ok()?;
    if target.is_empty() || target.starts_with('/') || target.ends_with('/') {
        return None;
    }
    let dir = link.rsplit_once('/').map_or("", |(dir, _)| dir);
    let mut parts: Vec<_> = dir.split('/').filter(|part| !part.is_empty()).collect();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            name => parts.push(name),
        }
    }
    Some(parts.join("/"))
}

pub(crate) fn get_content(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let path = ctx.param("path")?.trim_matches('/');
    let reference = ctx
        .query()
        .get("ref")
        .filter(|r| !r.is_empty())
        .unwrap_or(&repo.default_branch);
    let (git, tx) = (ctx.git(), ctx.tx());
    let (_, commit) = commit_or_prefix(git, tx, repo.id, reference)
        .ok_or_else(|| ApiError::new(404, format!("No commit found for the ref {reference}")))?;
    let tree = ContentTree {
        git,
        tx,
        repo: repo.id,
        root: commit.tree,
    };
    let (mode, id) = tree.entry(path).ok_or_else(ApiError::not_found)?;
    let links = Links::of(ctx)?;
    let at = At {
        links: &links,
        urls: ctx.urls(),
        reference,
        lists_submodule_type: ctx.header("x-github-api-version") == Some("2026-03-10"),
    };
    if mode == EntryMode::Submodule {
        let urls = tree.submodule_urls().ok_or_else(ApiError::not_found)?;
        let url = urls.get(path).ok_or_else(ApiError::not_found)?;
        return Reply::json(&at.submodule(path, id, Some(url), false));
    }
    let data = git
        .object(tx, repo.id, id)
        .map_err(|_| ApiError::not_found())?
        .data;
    let modified = if matches!(data, ObjectData::Tree(_)) {
        repo.updated_at
    } else {
        commit.committer.time
    };
    let reply = match data {
        ObjectData::Blob(data) if mode == EntryMode::Symlink => {
            if let Some((_, target)) = tree.file_target(path, &data) {
                file(ctx, &at, path, id, &target)
            } else {
                Reply::json(&Symlink {
                    content: at.content("symlink", path, id, ObjectKind::Blob, data.len(), None),
                    target: String::from_utf8_lossy(&data).into_owned(),
                })
            }
        }
        ObjectData::Blob(data) => file(ctx, &at, path, id, &data),
        ObjectData::Tree(entries) => {
            let entries = entries.iter().take(MAX_DIRECTORY_ENTRIES);
            let urls = if entries.clone().any(|e| e.mode == EntryMode::Submodule) {
                tree.submodule_urls()
            } else {
                None
            };
            let listing = entries
                .map(|e| entry_content(&tree, &at, path, e, urls.as_ref()))
                .collect::<Result<Vec<_>, _>>()?;
            if accepts(ctx, "object") {
                let content = at.content("dir", path, id, ObjectKind::Tree, 0, None);
                Reply::json(&Directory {
                    content,
                    entries: listing,
                })
            } else {
                Reply::json(&listing)
            }
        }
        ObjectData::Commit(_) | ObjectData::Tag(_) => Err(ApiError::not_found()),
    }?;
    Ok(reply.modified(modified))
}

fn file(
    ctx: &Ctx<'_>,
    at: &At<'_>,
    path: &str,
    id: ObjectId,
    data: &[u8],
) -> Result<Reply, ApiError> {
    if data.len() > MAX_FILE_BYTES {
        return Err(ApiError::forbidden(concat!(
            "This endpoint can only return blobs smaller than 100 MB in size. ",
            "The requested blob is too large to fetch via the API, ",
            "but you can always clone the repository via Git to obtain it."
        ))
        .with_docs("https://docs.github.com/rest/repos/contents#get-repository-content")
        .with_error(FieldError {
            resource: "Blob".to_owned(),
            field: "data".to_owned(),
            code: "too_large".to_owned(),
            message: None,
            value: None,
        }));
    }
    if let Some(content_type) = accepted_type(ctx, "raw") {
        return typed_reply(&content_type, data.to_vec())?
            .header(http::header::ETAG, &format!("\"{id}\""));
    }
    let content = if data.len() > MAX_INLINE_BYTES {
        ("none", String::new())
    } else {
        ("base64", wrapped_base64(data))
    };
    Reply::json(&at.content(
        "file",
        path,
        id,
        ObjectKind::Blob,
        data.len(),
        Some(content),
    ))?
    .header(http::header::ETAG, &format!("\"{id}\""))
}

fn entry_content(
    tree: &ContentTree<'_>,
    at: &At<'_>,
    dir: &str,
    e: &TreeEntry,
    submodule_urls: Option<&SubmoduleUrls>,
) -> Result<Content, ApiError> {
    let path = if dir.is_empty() {
        e.name.clone()
    } else {
        format!("{dir}/{}", e.name)
    };
    let (kind, object, size) = match e.mode {
        EntryMode::Tree => ("dir", ObjectKind::Tree, 0),
        EntryMode::Submodule => {
            let url = submodule_urls.and_then(|urls| urls.get(&path).map(String::as_str));
            return Ok(at.submodule(&path, e.id, url, true));
        }
        _ => {
            let ObjectData::Blob(data) = tree.git.object(tree.tx, tree.repo, e.id)?.data else {
                return Err(ApiError::internal("a file entry is not a blob"));
            };
            let kind = if e.mode == EntryMode::Symlink && tree.file_target(&path, &data).is_none() {
                "symlink"
            } else {
                "file"
            };
            (kind, ObjectKind::Blob, data.len())
        }
    };
    Ok(at.content(kind, &path, e.id, object, size, None))
}

#[cfg(test)]
mod tests {
    use super::{
        API_KEPT, DOWNLOAD_KEPT, DOWNLOAD_REF_KEPT, HTML_REF_KEPT, URL_REF_KEPT, escaped_path,
    };

    #[test]
    fn a_path_is_escaped_as_github_writes_each_link() {
        // Given paths of live files, with the url and download_url that gh api answered for each on 2026-12-03
        let cases = [
            (
                "Documentation/devicetree/bindings/sound/adi,adau1372.yaml",
                "Documentation/devicetree/bindings/sound/adi,adau1372.yaml",
                "Documentation/devicetree/bindings/sound/adi%2Cadau1372.yaml",
            ),
            (
                "compiler/elidedJSImport2(module=commonjs).js",
                "compiler/elidedJSImport2(module=commonjs).js",
                "compiler/elidedJSImport2(module%3Dcommonjs).js",
            ),
            (
                "tests/completionsImport_filteredByPackageJson_@typesOnly_test.go",
                "tests/completionsImport_filteredByPackageJson_@typesOnly_test.go",
                "tests/completionsImport_filteredByPackageJson_%40typesOnly_test.go",
            ),
            (
                "coroutine/async_drop-{closure#0}.[AsyncInt;2].StateTransform.diff",
                "coroutine/async_drop-%7Bclosure%230%7D.[AsyncInt;2].StateTransform.diff",
                "coroutine/async_drop-%7Bclosure#0}.[AsyncInt;2].StateTransform.diff",
            ),
            (
                "AsyncReference_'__.diff",
                "AsyncReference_'__.diff",
                "AsyncReference_'__.diff",
            ),
            (
                "tests/rustdoc-html/invalid$crate$name.rs",
                "tests/rustdoc-html/invalid$crate$name.rs",
                "tests/rustdoc-html/invalid%24crate%24name.rs",
            ),
            (
                "deps/cares/m4/lt~obsolete.m4",
                "deps/cares/m4/lt~obsolete.m4",
                "deps/cares/m4/lt%7Eobsolete.m4",
            ),
            ("C++.gitignore", "C%2B%2B.gitignore", "C++.gitignore"),
            (
                "with space/a b.txt",
                "with%20space/a%20b.txt",
                "with%20space/a%20b.txt",
            ),
        ];

        // When each is escaped for the API and web links and for download_url
        // Then each matches the live link
        for (path, api, download) in cases {
            assert_eq!(escaped_path(path, API_KEPT), api, "{path}");
            assert_eq!(escaped_path(path, DOWNLOAD_KEPT), download, "{path}");
        }
    }

    #[test]
    fn a_ref_is_escaped_as_github_writes_each_link() {
        // Given refs with the url, html_url and download_url that gh api answered for each on 2026-12-03 and 2026-12-05
        // (k3s-io/k3s readme?ref=v1.37.3+k3s1, cli/cli readme?ref=@, ?ref=trunk~1, ?ref=trunk^0,
        // and ?ref=trunk^{/#}, ^{/&}, ^{/[]]} and ^{/;})
        let cases = [
            (
                "trunk^{/#}",
                "trunk%5E%7B/%23%7D",
                "trunk%5E%7B/#%7D",
                "trunk%5E%7B/%23%7D",
            ),
            (
                "trunk^{/&}",
                "trunk%5E%7B/&%7D",
                "trunk%5E%7B/&%7D",
                "trunk%5E%7B/%26%7D",
            ),
            (
                "trunk^{/[]]}",
                "trunk%5E%7B/[]]%7D",
                "trunk%5E%7B/%5B%5D%5D%7D",
                "trunk%5E%7B/%5B%5D%5D%7D",
            ),
            (
                "trunk^{/;}",
                "trunk%5E%7B/;%7D",
                "trunk%5E%7B/;%7D",
                "trunk%5E%7B/%3B%7D",
            ),
            (
                "v1.37.3+k3s1",
                "v1.37.3%2Bk3s1",
                "v1.37.3+k3s1",
                "v1.37.3%2Bk3s1",
            ),
            ("@", "@", "@", "%40"),
            ("trunk~1", "trunk~1", "trunk~1", "trunk%7E1"),
            ("trunk^0", "trunk%5E0", "trunk%5E0", "trunk%5E0"),
        ];

        // When each is escaped for the url query, html_url and download_url
        // Then each matches the live link
        for (reference, url, html, download) in cases {
            assert_eq!(escaped_path(reference, URL_REF_KEPT), url, "{reference}");
            assert_eq!(escaped_path(reference, HTML_REF_KEPT), html, "{reference}");
            assert_eq!(
                escaped_path(reference, DOWNLOAD_REF_KEPT),
                download,
                "{reference}"
            );
        }
    }
}
