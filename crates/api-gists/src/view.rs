use std::borrow::Cow;
use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hubdouble_model::Timestamp;
use hubdouble_render::{SimpleUser, Urls, escape};
use hubdouble_store::{Accounts, Tx};
use serde::Serialize;

use crate::rows::{File, Gist, Revision, Revisions};

pub(crate) const CONTENT_BUDGET: usize = 900 * 1024;

fn share<'c>(content: &'c str, budget: &mut usize) -> &'c str {
    let mut end = content.len().min(*budget);
    while !content.is_char_boundary(end) {
        end -= 1;
    }
    *budget -= end;
    &content[..end]
}

fn encode64(bytes: &[u8]) -> String {
    let flat = STANDARD.encode(bytes);
    let mut out = String::with_capacity(flat.len() + flat.len() / 60 + 1);
    for line in flat.as_bytes().chunks(60) {
        out.push_str(std::str::from_utf8(line).unwrap_or_default());
        out.push('\n');
    }
    out
}
pub(crate) const MAX_FILES: usize = 300;
pub(crate) const MAX_HISTORY: usize = 30;
pub(crate) const COUNTED_REVISIONS: usize = 10;

const NAMES: &[(&str, &str, Option<&str>)] = &[
    ("COPYING", "text/plain", Some("Text")),
    ("Dockerfile", "text/plain", Some("Dockerfile")),
    ("LICENSE", "text/plain", Some("Text")),
];

const KINDS: &[(&str, &str, Option<&str>)] = &[
    ("bash", "text/plain", Some("Shell")),
    ("c", "text/plain", Some("C")),
    ("cjs", "text/javascript", Some("JavaScript")),
    ("cpp", "text/plain", Some("C++")),
    ("cs", "text/plain", Some("C#")),
    ("css", "text/css", Some("CSS")),
    ("csv", "text/csv", Some("CSV")),
    ("diff", "text/plain", Some("Diff")),
    ("gif", "image/gif", None),
    ("go", "text/plain", Some("Go")),
    ("h", "text/plain", Some("C++")),
    ("html", "text/html", Some("HTML")),
    ("ipynb", "text/plain", Some("Jupyter Notebook")),
    ("jpg", "image/jpeg", None),
    ("js", "text/javascript", Some("JavaScript")),
    ("json", "application/json", Some("JSON")),
    ("lean", "text/plain", Some("Lean 4")),
    ("log", "text/plain", None),
    ("lua", "text/plain", Some("Lua")),
    ("m3u", "audio/x-mpegurl", Some("M3U")),
    ("markdown", "text/markdown", Some("Markdown")),
    ("md", "text/markdown", Some("Markdown")),
    ("mjs", "text/javascript", Some("JavaScript")),
    ("mp4", "application/mp4", None),
    ("patch", "text/plain", Some("Diff")),
    ("php", "application/x-httpd-php", Some("PHP")),
    ("png", "image/png", None),
    ("ps1", "application/x-msdos-program", Some("PowerShell")),
    ("py", "application/x-python", Some("Python")),
    ("r", "text/plain", Some("R")),
    ("rb", "application/x-ruby", Some("Ruby")),
    ("rs", "application/rls-services+xml", Some("Rust")),
    ("sh", "application/x-sh", Some("Shell")),
    ("sql", "application/x-sql", Some("SQL")),
    ("svg", "image/svg+xml", Some("SVG")),
    ("toml", "text/plain", Some("TOML")),
    ("ts", "video/MP2T", Some("TypeScript")),
    ("tsv", "text/tab-separated-values", Some("TSV")),
    ("txt", "text/plain", Some("Text")),
    ("vtt", "text/vtt", Some("WebVTT")),
    ("vue", "text/plain", Some("Vue")),
    ("xml", "application/xml", Some("XML")),
    ("yaml", "text/x-yaml", Some("YAML")),
    ("yml", "text/x-yaml", Some("YAML")),
];

pub(crate) fn kind(name: &str) -> (&'static str, Option<&'static str>) {
    if let Some((_, kind, language)) = NAMES.iter().find(|(n, _, _)| *n == name) {
        return (kind, *language);
    }
    let extension = name.rsplit_once('.').map_or("", |(_, e)| e);
    let lower = extension.bytes().map(|b| b.to_ascii_lowercase());
    KINDS
        .binary_search_by(|(e, _, _)| e.bytes().cmp(lower.clone()))
        .map_or(("text/plain", None), |at| (KINDS[at].1, KINDS[at].2))
}

fn shown_as_caret(c: char) -> bool {
    (c.is_ascii_control() && !matches!(c, '\t' | '\n' | '\r')) || c == '\u{7f}'
}

fn caret(text: &str) -> Cow<'_, str> {
    if !text.chars().any(shown_as_caret) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        if shown_as_caret(c) {
            out.push('^');
            out.push(char::from((c as u8) ^ 0x40));
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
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
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    additions: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    deletions: Option<u32>,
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

impl GistView<'_> {
    pub(crate) fn without_forks_and_history(mut self) -> Self {
        self.forks = None;
        self.history = None;
        self
    }
}

pub(crate) struct View<'a> {
    pub(crate) tx: &'a Tx,
    pub(crate) urls: &'a Urls,
    pub(crate) base64: bool,
}

impl<'a> View<'a> {
    fn user(&self, id: i64) -> SimpleUser {
        SimpleUser::new(self.urls, self.tx.table::<Accounts>().author(id))
    }

    fn api(&self, gist: &Gist) -> String {
        format!("{}/gists/{}", self.urls.api, gist.key)
    }

    pub(crate) fn commit(&self, gist: &Gist, r: &Revision, rank: usize) -> CommitView {
        let counted = rank < COUNTED_REVISIONS;
        CommitView {
            user: self.user(r.user_id),
            version: r.version.clone(),
            committed_at: r.committed_at,
            change_status: ChangeStatus {
                total: counted.then_some(r.additions + r.deletions),
                additions: counted.then_some(r.additions),
                deletions: counted.then_some(r.deletions),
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
        budget: &mut usize,
        full: bool,
    ) -> FileView<'g> {
        let (kind, language) = kind(name);
        let shown = share(&f.content, budget);
        let language = language.filter(|_| f.content.is_empty() || !shown.is_empty());
        let (content, truncated) = if full {
            let content = if self.base64 {
                Cow::Owned(encode64(shown.as_bytes()))
            } else {
                caret(shown)
            };
            (Some(content), Some(shown.len() < f.content.len()))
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
            files.insert(
                name,
                self.file(gist, &owner.login, name, f, &mut budget, full),
            );
        }
        let truncated = at.is_some_and(|r| r.files.len() > MAX_FILES);
        let history = full.then(|| {
            revisions
                .children(gist.id)
                .rev()
                .enumerate()
                .skip_while(|(_, r)| at.is_some_and(|at| r.id > at.id))
                .take(MAX_HISTORY)
                .map(|(rank, r)| self.commit(gist, r, rank))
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
        assert_eq!(kind("hide.css"), ("text/css", Some("CSS")));
        assert_eq!(kind("main_test.go"), ("text/plain", Some("Go")));
        assert_eq!(kind("pcm_pulse.c"), ("text/plain", Some("C")));
        assert_eq!(kind("Certificate.cs"), ("text/plain", Some("C#")));
        assert_eq!(kind("gpumon.bash"), ("text/plain", Some("Shell")));
        assert_eq!(kind("Sample.vtt"), ("text/vtt", Some("WebVTT")));
        assert_eq!(kind("VCylinder.lean"), ("text/plain", Some("Lean 4")));
        assert_eq!(kind("Dockerfile"), ("text/plain", Some("Dockerfile")));
        assert_eq!(kind("COPYING"), ("text/plain", Some("Text")));
        assert_eq!(kind("schema.sql"), ("application/x-sql", Some("SQL")));
        assert_eq!(
            kind("results.tsv"),
            ("text/tab-separated-values", Some("TSV"))
        );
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
    fn control_characters_show_in_caret_notation_and_line_ends_stay() {
        // Given text with an escape sequence, a NUL, a unit separator, a delete and line ends
        let text = "\u{1b}[2mdim\u{0}x\u{1f}y\u{7f}\tz\r\n";

        // Then the controls show as GitHub writes them, and tabs and line ends stay
        assert_eq!(caret(text), "^[[2mdim^@x^_y^?\tz\r\n");
        assert!(matches!(caret("plain\n"), Cow::Borrowed("plain\n")));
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
