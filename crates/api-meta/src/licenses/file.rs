use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use hubdouble_git::{EntryMode, Git, ObjectData, ObjectId, TreeEntry};
use hubdouble_model::ApiError;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Tx};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Serialize;

use super::detect::{MAX_LICENSE_BYTES, file_score, license_of};
use super::{License, Simple};
use crate::media;

const DOCS: &str =
    "https://docs.github.com/rest/licenses/licenses#get-the-license-for-a-repository";
const BASE64_LINE: usize = 60;
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
const MAX_INLINE_BYTES: usize = 1024 * 1024;
const LESSER_FILE: &str = "copying.lesser";
const MAX_RENDERED_BYTES: usize = 64 * 1024;

#[derive(Serialize)]
struct Links<'a> {
    #[serde(rename = "self")]
    own: &'a str,
    git: &'a str,
    html: &'a str,
}

#[derive(Serialize)]
struct LicenseFile<'a> {
    name: &'a str,
    path: &'a str,
    sha: ObjectId,
    size: usize,
    url: &'a str,
    html_url: &'a str,
    git_url: &'a str,
    download_url: String,
    #[serde(rename = "type")]
    kind: &'static str,
    content: String,
    encoding: &'static str,
    #[serde(rename = "_links")]
    links: Links<'a>,
    license: Simple<'a>,
}

fn missing() -> ApiError {
    ApiError::not_found().with_docs(DOCS)
}

fn wrapped_base64(data: &[u8]) -> String {
    let encoded = STANDARD.encode(data);
    let mut out = String::with_capacity(encoded.len() + encoded.len() / BASE64_LINE + 1);
    let mut rest = encoded.as_str();
    while !rest.is_empty() {
        let (line, tail) = rest.split_at(rest.len().min(BASE64_LINE));
        out.push_str(line);
        out.push('\n');
        rest = tail;
    }
    out
}

fn plain_html(name: &str, text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 128);
    out.push_str("<div id=\"readme\" class=\"\" data-path=\"");
    escape(&mut out, name, true);
    out.push_str("\"><div class=\"plain\"><pre style=\"white-space: pre-wrap\">");
    escape(&mut out, text, false);
    out.push_str("</pre></div></div>");
    out
}

fn is_markdown(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, extension)| {
        ["md", "markdown", "mdown", "mkdn"]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

fn markdown_html(name: &str, mut rendered: String) -> String {
    let mut frame = String::from("<div id=\"readme\" class=\"md\" data-path=\"");
    escape(&mut frame, name, true);
    frame.push_str(
        "\"><article class=\"markdown-body entry-content container-lg\" itemprop=\"text\">",
    );
    rendered.reserve(frame.len() + 16);
    rendered.insert_str(0, &frame);
    rendered.push_str("</article></div>");
    rendered
}

fn escape(out: &mut String, text: &str, attribute: bool) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
}

fn is_file(entry: &TreeEntry) -> bool {
    matches!(entry.mode, EntryMode::File | EntryMode::Executable)
}

fn chosen(entries: &[TreeEntry]) -> Option<(&str, ObjectId)> {
    let mut best: Option<(u32, &str, ObjectId)> = None;
    for entry in entries.iter().filter(|entry| is_file(entry)) {
        let score = file_score(&entry.name);
        if score > best.map_or(0, |(most, _, _)| most) {
            best = Some((score, &entry.name, entry.id));
        }
    }
    best.map(|(_, name, id)| (name, id))
}

fn known(data: &[u8]) -> Option<&'static License> {
    (data.len() <= MAX_LICENSE_BYTES)
        .then(|| license_of(&String::from_utf8_lossy(data)))
        .flatten()
}

fn lesser(git: &Git, tx: &Tx, repo: i64, entries: &[TreeEntry]) -> Option<&'static License> {
    let entry = entries
        .iter()
        .find(|entry| is_file(entry) && entry.name.eq_ignore_ascii_case(LESSER_FILE))?;
    let ObjectData::Blob(text) = git.object(tx, repo, entry.id).ok()?.data else {
        return None;
    };
    known(&text).filter(|license| license.key.starts_with("lgpl-"))
}

pub(crate) fn for_repo(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let asked = ctx.query().get("ref");
    let reference = asked.unwrap_or(&repo.default_branch);
    let branch = format!("refs/heads/{}", repo.default_branch);
    let (git, tx) = (ctx.git(), ctx.tx());
    let commit = git
        .expression(tx, repo.id, asked.unwrap_or(&branch))
        .and_then(|object| git.peel_to_commit(tx, repo.id, object.id))
        .ok()
        .or_else(|| git.abbreviated_commit(tx, repo.id, &reference.to_ascii_lowercase()))
        .and_then(|id| git.object(tx, repo.id, id).ok())
        .ok_or_else(missing)?;
    let ObjectData::Commit(commit) = commit.data else {
        return Err(missing());
    };
    let ObjectData::Tree(entries) = git
        .object(tx, repo.id, commit.tree)
        .map_err(|_| missing())?
        .data
    else {
        return Err(missing());
    };
    let (name, sha) = chosen(&entries).ok_or_else(missing)?;
    let ObjectData::Blob(data) = git.object(tx, repo.id, sha).map_err(|_| missing())?.data else {
        return Err(missing());
    };
    let modified = commit.committer.time;
    if let Some(content_type) = media::asked(ctx, "raw") {
        let reply = media::typed(&content_type, Bytes::from_owner(data))?;
        return Ok(reply.modified(modified));
    }
    if let Some(content_type) = media::asked(ctx, "html") {
        let shown: &[u8] = if data.len() > MAX_INLINE_BYTES {
            &[]
        } else {
            &data
        };
        let text = String::from_utf8_lossy(shown);
        let page = if is_markdown(name) && data.len() <= MAX_RENDERED_BYTES {
            markdown_html(name, crate::markdown::file(&text, &ctx.urls().web))
        } else {
            plain_html(name, &text)
        };
        return Ok(media::typed(&content_type, page)?.modified(modified));
    }
    let license = known(&data).map(|license| {
        if license.key.starts_with("gpl-") {
            lesser(git, tx, repo.id, &entries).unwrap_or(license)
        } else {
            license
        }
    });
    let owner = tx
        .table::<Accounts>()
        .get(repo.owner_id)
        .ok_or_else(missing)?;
    let urls = ctx.urls();
    let full_name = format!("{}/{}", owner.login, repo.name);
    let segment = utf8_percent_encode(name, PATH_SEGMENT);
    let own = format!(
        "{}/repos/{full_name}/contents/{segment}?ref={reference}",
        urls.api
    );
    let html = format!("{}/{full_name}/blob/{reference}/{segment}", urls.web);
    let blob = format!("{}/repos/{full_name}/git/blobs/{sha}", urls.api);
    let (encoding, content) = if data.len() > MAX_INLINE_BYTES {
        ("none", String::new())
    } else {
        ("base64", wrapped_base64(&data))
    };
    let reply = Reply::json(&LicenseFile {
        name,
        path: name,
        sha,
        size: data.len(),
        url: &own,
        html_url: &html,
        git_url: &blob,
        download_url: format!("{}/{full_name}/raw/{reference}/{segment}", urls.web),
        kind: "file",
        content,
        encoding,
        links: Links {
            own: &own,
            git: &blob,
            html: &html,
        },
        license: license.map_or(Simple::OTHER, |license| license.simple(ctx)),
    })?;
    Ok(reply.modified(modified))
}
