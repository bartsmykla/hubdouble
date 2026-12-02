use std::borrow::Cow;
use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hubdouble_model::Timestamp;
use hubdouble_render::{SimpleUser, Urls, escape};
use hubdouble_store::{Accounts, Tx};
use serde::Serialize;

use crate::rows::{File, Gist, Revision, Revisions};

/// The most content that a single gist answers over all its files, in file order: live
/// `gists/e0f05523842220e3f37ff61b1115532e` answers 921 600 bytes of a 1 090 069-byte first file
/// and empty content for the two files after it, each `truncated` (2026-12-02).
pub(crate) const CONTENT_BUDGET: usize = 900 * 1024;

/// The part of `content` that fits what is left of `budget`, cut at a character boundary, and
/// that much less budget.
fn share<'c>(content: &'c str, budget: &mut usize) -> &'c str {
    let mut end = content.len().min(*budget);
    while !content.is_char_boundary(end) {
        end -= 1;
    }
    *budget -= end;
    &content[..end]
}

/// Base64 as Ruby's `Base64.encode64` writes it, which live GitHub answers for the base64 media
/// type: lines of 60 characters, each ended by a newline (`gh api -H 'Accept:
/// application/vnd.github.base64+json' gists/6cad326836d38bd3a7ae`, 2026-12-02).
fn encode64(bytes: &[u8]) -> String {
    let flat = STANDARD.encode(bytes);
    let mut out = String::with_capacity(flat.len() + flat.len() / 60 + 1);
    for line in flat.as_bytes().chunks(60) {
        out.push_str(std::str::from_utf8(line).unwrap_or_default());
        out.push('\n');
    }
    out
}
/// The most files that a gist answers.
pub(crate) const MAX_FILES: usize = 300;
/// The most revisions in a single gist's `history`, as live
/// `gists/968220c97e8da1d047a9a480fa432e54` answers 30 of more (2026-12-02).
pub(crate) const MAX_HISTORY: usize = 30;

const KINDS: &[(&str, &str, Option<&str>)] = &[
    ("cpp", "text/plain", Some("C++")),
    ("csv", "text/csv", Some("CSV")),
    ("h", "text/plain", Some("C++")),
    ("html", "text/html", Some("HTML")),
    ("jpg", "image/jpeg", None),
    ("js", "text/javascript", Some("JavaScript")),
    ("json", "application/json", Some("JSON")),
    ("log", "text/plain", None),
    ("lua", "text/plain", Some("Lua")),
    ("md", "text/markdown", Some("Markdown")),
    ("mjs", "text/javascript", Some("JavaScript")),
    ("patch", "text/plain", Some("Diff")),
    ("php", "application/x-httpd-php", Some("PHP")),
    ("png", "image/png", None),
    ("py", "application/x-python", Some("Python")),
    ("rb", "application/x-ruby", Some("Ruby")),
    ("rs", "application/rls-services+xml", Some("Rust")),
    ("sh", "application/x-sh", Some("Shell")),
    ("svg", "image/svg+xml", Some("SVG")),
    ("toml", "text/plain", Some("TOML")),
    ("ts", "video/MP2T", Some("TypeScript")),
    ("txt", "text/plain", Some("Text")),
    ("xml", "application/xml", Some("XML")),
    ("yaml", "text/x-yaml", Some("YAML")),
    ("yml", "text/x-yaml", Some("YAML")),
];

/// The `type` and `language` of a file name, as live gists give them for its extension.
pub(crate) fn kind(name: &str) -> (&'static str, Option<&'static str>) {
    let extension = name.rsplit_once('.').map_or("", |(_, e)| e);
    let lower = extension.bytes().map(|b| b.to_ascii_lowercase());
    KINDS
        .binary_search_by(|(e, _, _)| e.bytes().cmp(lower.clone()))
        .map_or(("text/plain", None), |at| (KINDS[at].1, KINDS[at].2))
}

#[derive(Serialize)]
pub(crate) struct FileView<'a> {
    filename: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    language: Option<&'static str>,
    raw_url: String,
    size: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<Cow<'a, str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding: Option<&'static str>,
}

#[derive(Serialize)]
pub(crate) struct ChangeStatus {
    total: u32,
    additions: u32,
    deletions: u32,
}

#[derive(Serialize)]
pub(crate) struct CommitView {
    user: SimpleUser,
    version: String,
    committed_at: Timestamp,
    change_status: ChangeStatus,
    url: String,
}

#[derive(Serialize)]
pub(crate) struct GistView<'a> {
    url: String,
    forks_url: String,
    commits_url: String,
    id: &'a str,
    node_id: &'a str,
    git_pull_url: String,
    git_push_url: String,
    html_url: String,
    files: BTreeMap<&'a str, FileView<'a>>,
    public: bool,
    created_at: Timestamp,
    updated_at: Timestamp,
    description: Option<&'a str>,
    comments: i64,
    user: Option<()>,
    comments_enabled: bool,
    comments_url: String,
    owner: SimpleUser,
    #[serde(skip_serializing_if = "Option::is_none")]
    forks: Option<Vec<ForkView>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    history: Option<Vec<CommitView>>,
    truncated: bool,
}

#[derive(Serialize)]
pub(crate) struct ForkView {
    id: String,
    url: String,
    user: SimpleUser,
    created_at: Timestamp,
    updated_at: Timestamp,
}

pub(crate) struct View<'a> {
    pub(crate) tx: &'a Tx,
    pub(crate) urls: &'a Urls,
    /// Whether a single gist answers each file's content in base64.
    pub(crate) base64: bool,
}

impl<'a> View<'a> {
    fn user(&self, id: i64) -> SimpleUser {
        SimpleUser::new(self.urls, self.tx.table::<Accounts>().author(id))
    }

    fn api(&self, gist: &Gist) -> String {
        format!("{}/gists/{}", self.urls.api, gist.key)
    }

    pub(crate) fn commit(&self, gist: &Gist, r: &Revision) -> CommitView {
        CommitView {
            user: self.user(r.user_id),
            version: r.version.clone(),
            committed_at: r.committed_at,
            change_status: ChangeStatus {
                total: r.additions + r.deletions,
                additions: r.additions,
                deletions: r.deletions,
            },
            url: format!("{}/{}", self.api(gist), r.version),
        }
    }

    fn file<'g>(
        &self,
        gist: &Gist,
        login: &str,
        name: &'g str,
        f: &'g File,
        budget: Option<&mut usize>,
    ) -> FileView<'g> {
        let (kind, language) = kind(name);
        let full = budget.is_some();
        let (content, truncated) = if let Some(budget) = budget {
            let shown = share(&f.content, budget);
            let end = shown.len();
            let content = if self.base64 {
                Cow::Owned(encode64(shown.as_bytes()))
            } else {
                Cow::Borrowed(shown)
            };
            (Some(content), Some(end < f.content.len()))
        } else {
            (None, None)
        };
        FileView {
            filename: name,
            kind,
            language,
            raw_url: format!(
                "{}/gist/{login}/{}/raw/{}/{}",
                self.urls.web,
                gist.key,
                f.blob,
                escape(name)
            ),
            size: f.content.len(),
            truncated,
            content,
            encoding: full.then_some(if self.base64 { "base64" } else { "utf-8" }),
        }
    }

    /// A gist at `revision`, its latest revision when `None`. `full` adds the content of each
    /// file, the forks and the history up to that revision, as a single gist answers them.
    pub(crate) fn gist<'g>(
        &self,
        gist: &'g Gist,
        revision: Option<&'g Revision>,
        full: bool,
    ) -> GistView<'g>
    where
        'a: 'g,
    {
        let revisions = self.tx.table::<Revisions>();
        let at = revision.or_else(|| revisions.children(gist.id).next_back().map(AsRef::as_ref));
        let owner = self.tx.table::<Accounts>().author(gist.owner_id);
        let api = self.api(gist);
        let mut files: BTreeMap<&str, FileView<'_>> = BTreeMap::new();
        let mut budget = CONTENT_BUDGET;
        for (name, f) in at.into_iter().flat_map(|r| r.files.iter()).take(MAX_FILES) {
            let budget = full.then_some(&mut budget);
            files.insert(name, self.file(gist, &owner.login, name, f, budget));
        }
        let truncated = at.is_some_and(|r| r.files.len() > MAX_FILES);
        let history = full.then(|| {
            revisions
                .children(gist.id)
                .rev()
                .skip_while(|r| at.is_some_and(|at| r.id > at.id))
                .take(MAX_HISTORY)
                .map(|r| self.commit(gist, r))
                .collect()
        });
        let forks = full.then(|| {
            self.tx
                .table::<crate::rows::Gists>()
                .referring(gist.id)
                .map(|f| ForkView {
                    id: f.key.clone(),
                    url: self.api(f),
                    user: self.user(f.owner_id),
                    created_at: f.created_at,
                    updated_at: f.updated_at,
                })
                .collect()
        });
        GistView {
            url: match revision {
                Some(r) => format!("{api}/{}", r.version),
                None => api.clone(),
            },
            forks_url: format!("{api}/forks"),
            commits_url: format!("{api}/commits"),
            id: &gist.key,
            node_id: &gist.node_id,
            git_pull_url: format!("{}/gist/{}.git", self.urls.web, gist.key),
            git_push_url: format!("{}/gist/{}.git", self.urls.web, gist.key),
            html_url: format!("{}/gist/{}/{}", self.urls.web, owner.login, gist.key),
            files,
            public: gist.public,
            created_at: gist.created_at,
            updated_at: gist.updated_at,
            description: gist.description.as_deref(),
            comments: 0,
            user: None,
            comments_enabled: true,
            comments_url: format!("{api}/comments"),
            owner: SimpleUser::new(self.urls, owner),
            forks,
            history,
            truncated,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kind_table_is_sorted_and_reads_extensions_without_case() {
        // Given the table that a binary search reads
        // Then it is sorted, and an extension is found in any case
        assert!(KINDS.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(kind("README.MD"), ("text/markdown", Some("Markdown")));
        assert_eq!(kind("run.log"), ("text/plain", None));
        assert_eq!(kind("Makefile"), ("text/plain", None));
    }

    #[test]
    fn the_content_budget_is_shared_by_the_files_in_order() {
        // Given the live gist's sizes: a first file of 1 090 069 bytes and two smaller ones
        let first = "a".repeat(1_090_069);
        let mut budget = CONTENT_BUDGET;

        // When the files take their share in order
        let shares = [
            share(&first, &mut budget).len(),
            share(&"b".repeat(7_976), &mut budget).len(),
            share(&"c".repeat(11_171), &mut budget).len(),
        ];

        // Then the first file gets 921 600 bytes and the others nothing, as live GitHub answers
        assert_eq!(shares, [921_600, 0, 0]);

        // And a character is never cut
        let mut budget = 2;
        assert_eq!(share("aé", &mut budget), "a");
    }

    #[test]
    fn base64_comes_in_lines_of_60_characters_as_ruby_writes_it() {
        // Given 50 bytes, whose base64 is 68 characters
        let encoded = encode64(&[0; 50]);

        // Then it is a line of 60, a line of 8, each ended by a newline
        let lines: Vec<usize> = encoded.split_terminator('\n').map(str::len).collect();
        assert_eq!(lines, [60, 8]);
        assert!(encoded.ends_with('\n'));
        assert_eq!(encode64(b""), "");
    }
}
