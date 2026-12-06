use comrak::{Options, markdown_to_html};
use hubdouble_git::{EntryMode, ObjectData, ObjectId};
use hubdouble_model::ApiError;
use hubdouble_rest::{Ctx, Reply};

use super::{At, ContentTree, file};
use crate::common::{Links, accepted_type, commit_or_prefix, typed_reply};

const MARKDOWN: [&str; 8] = [
    "md", "markdown", "mdown", "mkdn", "mkd", "mdwn", "mdtxt", "mdtext",
];
const ROOT_FALLBACKS: [&str; 2] = [".github", "docs"];
const MISSING_REF_DOCS: &str = "https://docs.github.com/v3/repos/contents/";
const ROOT_DOCS: &str = "https://docs.github.com/rest/repos/contents#get-a-repository-readme";
const DIR_DOCS: &str =
    "https://docs.github.com/rest/repos/contents#get-a-repository-readme-for-a-directory";

pub(crate) fn get_readme(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    readme(ctx, None)
}

pub(crate) fn get_readme_in_directory(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let given = ctx.param("dir")?;
    if given.starts_with("//") || given.ends_with("///") {
        return Err(ApiError::not_found().with_docs(DIR_DOCS));
    }
    let dir = given.trim_matches('/').to_owned();
    readme(ctx, Some(&dir))
}

fn is_readme(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "readme" || lower.starts_with("readme.")
}

fn joined(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

impl ContentTree<'_> {
    fn readme_in(&self, dir: &str) -> Option<(String, EntryMode, ObjectId)> {
        let (EntryMode::Tree, id) = self.entry(dir)? else {
            return None;
        };
        let ObjectData::Tree(entries) = self.git.object(self.tx, self.repo, id).ok()?.data else {
            return None;
        };
        entries
            .iter()
            .find(|e| {
                matches!(
                    e.mode,
                    EntryMode::File | EntryMode::Executable | EntryMode::Symlink
                ) && is_readme(&e.name)
            })
            .map(|e| (joined(dir, &e.name), e.mode, e.id))
    }

    fn root_dir(&self, name: &str) -> Option<String> {
        let ObjectData::Tree(entries) = self.git.object(self.tx, self.repo, self.root).ok()?.data
        else {
            return None;
        };
        entries
            .iter()
            .find(|e| e.mode == EntryMode::Tree && e.name.eq_ignore_ascii_case(name))
            .map(|e| e.name.clone())
    }

    fn readme(&self, dir: Option<&str>) -> Option<(String, EntryMode, ObjectId)> {
        if let Some(dir) = dir {
            return self.readme_in(dir);
        }
        self.readme_in("").or_else(|| {
            ROOT_FALLBACKS
                .iter()
                .filter_map(|name| self.root_dir(name))
                .find_map(|dir| self.readme_in(&dir))
        })
    }
}

fn readme(ctx: &Ctx<'_>, dir: Option<&str>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let given = ctx.query().get("ref");
    let reference = given.unwrap_or(&repo.default_branch);
    let (git, tx) = (ctx.git(), ctx.tx());
    let docs = if dir.is_some() { DIR_DOCS } else { ROOT_DOCS };
    let not_found = || ApiError::not_found().with_docs(docs);
    if !git.has_refs(tx, repo.id)
        || given.is_some_and(str::is_empty)
        || dir.is_some_and(|d| d.contains("//"))
    {
        return Err(not_found());
    }
    let (_, commit) = commit_or_prefix(git, tx, repo.id, reference).ok_or_else(|| {
        ApiError::new(404, format!("No commit found for the ref {reference}"))
            .with_docs(MISSING_REF_DOCS)
    })?;
    let tree = ContentTree {
        git,
        tx,
        repo: repo.id,
        root: commit.tree,
    };
    let (path, mode, id) = tree
        .readme(dir.filter(|d| !matches!(*d, "" | ".")))
        .ok_or_else(not_found)?;
    let ObjectData::Blob(data) = git.object(tx, repo.id, id).map_err(|_| not_found())?.data else {
        return Err(not_found());
    };
    let (id, data) = if mode == EntryMode::Symlink {
        tree.file_target(&path, &data).ok_or_else(not_found)?
    } else {
        (id, data)
    };
    if accepted_type(ctx, "raw").is_none()
        && let Some(content_type) = accepted_type(ctx, "html")
    {
        return Ok(typed_reply(&content_type, html(&path, &data))?
            .header(http::header::ETAG, &format!("\"{id}\""))?
            .modified(commit.committer.time));
    }
    let links = Links::of(ctx)?;
    let at = At {
        links: &links,
        urls: ctx.urls(),
        reference,
        lists_submodule_type: false,
    };
    Ok(file(ctx, &at, &path, id, &data)?.modified(commit.committer.time))
}

fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
    out
}

fn options() -> Options<'static> {
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;
    options.extension.footnotes = true;
    options.render.github_pre_lang = true;
    options
}

fn html(path: &str, data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    let name = path.rsplit('/').next().unwrap_or(path);
    let markdown = name
        .rsplit_once('.')
        .is_some_and(|(_, ext)| MARKDOWN.iter().any(|m| ext.eq_ignore_ascii_case(m)));
    let data_path = escaped(path);
    if markdown {
        format!(
            "<div id=\"readme\" class=\"md\" data-path=\"{data_path}\"><article class=\"markdown-body entry-content container-lg\" itemprop=\"text\">{}</article></div>",
            markdown_to_html(&text, &options())
        )
    } else {
        format!(
            "<div id=\"readme\" class=\"\" data-path=\"{data_path}\"><div class=\"plain\"><pre style=\"white-space: pre-wrap\">{}</pre></div></div>",
            escaped(&text)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{html, is_readme};

    #[test]
    fn a_markdown_readme_renders_inside_githubs_article() {
        // Given a Markdown README
        let data = b"# GitHub CLI\n\nSome *text*.\n";

        // When it is rendered as the html media type answers it
        let page = html("README.md", data);

        // Then the rendering sits in the wrapper that live `gh api -H 'Accept: application/vnd.github.html' repos/cli/cli/readme` answered on 2026-12-03
        assert!(
            page.starts_with("<div id=\"readme\" class=\"md\" data-path=\"README.md\"><article class=\"markdown-body entry-content container-lg\" itemprop=\"text\">"),
            "{page}"
        );
        assert!(page.contains("<em>text</em>"), "{page}");
        assert!(page.ends_with("</article></div>"), "{page}");
    }

    #[test]
    fn a_plain_readme_renders_as_escaped_preformatted_text() {
        // Given a README without a Markup extension
        let data = b"plain <text> & more\n";

        // When it is rendered as the html media type answers it
        let page = html("docs/README", data);

        // Then it is escaped text in the wrapper that live `gh api -H 'Accept: application/vnd.github.html' repos/torvalds/linux/readme` answered on 2026-12-03
        assert_eq!(
            page,
            "<div id=\"readme\" class=\"\" data-path=\"docs/README\"><div class=\"plain\"><pre style=\"white-space: pre-wrap\">plain &lt;text&gt; &amp; more\n</pre></div></div>"
        );
    }

    #[test]
    fn a_readme_is_named_readme_with_any_extension_and_case() {
        // Given the names live repositories answered as their README on 2026-12-03 and others
        let readmes = [
            "README.md",
            "ReadMe.MD",
            "README.MD",
            "README",
            "README.rst",
        ];
        let others = ["READMEs.md", "read.me", "docs.md"];

        // When each is checked
        // Then only the README names count
        assert!(readmes.iter().all(|n| is_readme(n)));
        assert!(others.iter().all(|n| !is_readme(n)));
    }
}
