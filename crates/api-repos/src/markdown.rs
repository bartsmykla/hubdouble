mod dom;
mod links;
mod render;
mod sanitize;
#[cfg(test)]
mod tests;

use comrak::Options;

use dom::Node;

const VISIBLE_CHARS: usize = 200;
const ELLIPSIS_ROOM: usize = 3;

pub(crate) struct Place<'a> {
    pub(crate) web: &'a str,
    pub(crate) owner: &'a str,
    pub(crate) repo: &'a str,
    pub(crate) tag: &'a str,
}

pub(crate) struct Mentioned {
    pub(crate) organization: bool,
}

pub(crate) struct Referenced {
    pub(crate) id: i64,
    pub(crate) pull: bool,
}

pub(crate) trait Lookup {
    fn account(&self, login: &str) -> Option<Mentioned>;
    fn issue(&self, owner: &str, repo: &str, number: i64) -> Option<Referenced>;
    fn commit(&self, owner: &str, repo: &str, prefix: &str) -> Option<String>;
    /// Whether `owner/repo` is a repository that the description may name, whose commit and
    /// compare URLs GitHub shortens.
    fn repository(&self, owner: &str, repo: &str) -> bool;
    fn same_network(&self, owner: &str, repo: &str) -> bool;
    /// The repository whose issues a `#N` written in `owner/repo` names when `owner/repo` has no
    /// issue `N`: the parent of a fork with issues turned off, else none.
    fn issue_home(&self, owner: &str, repo: &str) -> Option<(String, String)>;
    /// The current owner and name of the repository that was `owner/repo` before a rename or a
    /// transfer, else none.
    fn renamed(&self, owner: &str, repo: &str) -> Option<(String, String)>;
}

pub(crate) struct Unknown;

impl Lookup for Unknown {
    fn account(&self, _: &str) -> Option<Mentioned> {
        None
    }

    fn issue(&self, _: &str, _: &str, _: i64) -> Option<Referenced> {
        None
    }

    fn commit(&self, _: &str, _: &str, _: &str) -> Option<String> {
        None
    }

    fn repository(&self, _: &str, _: &str) -> bool {
        false
    }

    fn same_network(&self, _: &str, _: &str) -> bool {
        false
    }

    fn issue_home(&self, _: &str, _: &str) -> Option<(String, String)> {
        None
    }

    fn renamed(&self, _: &str, _: &str) -> Option<(String, String)> {
        None
    }
}

fn options() -> Options<'static> {
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;
    options.extension.footnotes = true;
    options.extension.shortcodes = true;
    options.render.hardbreaks = true;
    options.render.r#unsafe = true;
    options.render.github_pre_lang = true;
    options
}

const FILTERED_TAGS: [&str; 9] = [
    "title",
    "textarea",
    "style",
    "xmp",
    "iframe",
    "noembed",
    "noframes",
    "script",
    "plaintext",
];

fn filtered_tag(tag: &str) -> bool {
    let name = tag.strip_prefix('/').unwrap_or(tag);
    FILTERED_TAGS.iter().any(|filtered| {
        name.get(..filtered.len())
            .is_some_and(|n| n.eq_ignore_ascii_case(filtered))
            && name.as_bytes().get(filtered.len()).is_some_and(|b| {
                matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'>')
                    || name[filtered.len()..].starts_with("/>")
            })
    })
}

fn tag_filter(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        out.push_str(if filtered_tag(rest) { "&lt;" } else { "<" });
    }
    out.push_str(rest);
    out
}

fn units(nodes: &[Node]) -> usize {
    nodes
        .iter()
        .map(|n| match n {
            Node::Text(t) => t.chars().count(),
            Node::Element(e) => units(&e.children),
            Node::Comment => 0,
        })
        .sum()
}

fn cut(nodes: &mut Vec<Node>, used: &mut usize) -> bool {
    let mut at = 0;
    while at < nodes.len() {
        if *used >= VISIBLE_CHARS {
            nodes.truncate(at);
            return true;
        }
        match &mut nodes[at] {
            Node::Text(t) => {
                let n = t.chars().count();
                if *used + n <= VISIBLE_CHARS {
                    *used += n;
                    at += 1;
                    continue;
                }
                if *used < VISIBLE_CHARS {
                    let room = match (VISIBLE_CHARS - ELLIPSIS_ROOM).checked_sub(*used) {
                        Some(room) if room > 0 => room,
                        _ => usize::from(VISIBLE_CHARS - *used >= 2),
                    };
                    let kept: String = t.chars().take(room).collect();
                    *t = kept + "…";
                    nodes.truncate(at + 1);
                } else {
                    nodes.truncate(at);
                }
                return true;
            }
            Node::Element(e) => {
                if cut(&mut e.children, used) {
                    let keep = at + usize::from(!e.children.is_empty());
                    nodes.truncate(keep);
                    return true;
                }
                at += 1;
            }
            Node::Comment => at += 1,
        }
    }
    false
}

fn trim_end(nodes: &mut Vec<Node>) {
    while let Some(last) = nodes.last_mut() {
        match last {
            Node::Text(t) => {
                let kept = t.trim_end_matches(['\n', ' ']).len();
                if kept > 0 {
                    t.truncate(kept);
                    return;
                }
                nodes.pop();
            }
            Node::Element(e) if e.name != "pre" => return trim_end(&mut e.children),
            Node::Element(_) | Node::Comment => return,
        }
    }
}

fn blank(node: Option<&Node>) -> bool {
    matches!(node, Some(Node::Text(t)) if t.bytes().all(|b| b.is_ascii_whitespace()))
}

fn drop_comments(nodes: &mut Vec<Node>) {
    let mut out: Vec<Node> = Vec::with_capacity(nodes.len());
    let mut rest = std::mem::take(nodes).into_iter().peekable();
    while let Some(node) = rest.next() {
        match node {
            Node::Comment => {
                if blank(rest.peek()) && blank(out.last()) {
                    rest.next();
                    if let Some(Node::Text(t)) = out.last_mut() {
                        " ".clone_into(t);
                    }
                }
            }
            Node::Element(mut e) => {
                drop_comments(&mut e.children);
                out.push(Node::Element(e));
            }
            text @ Node::Text(_) => out.push(text),
        }
    }
    sanitize::merge_text(&mut out);
    *nodes = out;
}

fn squeeze_text(text: &str, collapse: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text
        .chars()
        .filter(|c| *c >= ' ' || matches!(c, '\t' | '\n' | '\r' | '\u{b}'))
        .map(|c| {
            if c == '\u{b}' {
                char::REPLACEMENT_CHARACTER
            } else {
                c
            }
        })
        .peekable();
    while let Some(c) = chars.next() {
        if collapse
            && c.is_ascii_whitespace()
            && chars.peek().is_some_and(char::is_ascii_whitespace)
        {
            while chars.next_if(char::is_ascii_whitespace).is_some() {}
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out
}

fn squeeze(nodes: &mut [Node], in_pre: bool) {
    for node in nodes {
        match node {
            Node::Text(t) => *t = squeeze_text(t, !in_pre),
            Node::Element(e) => {
                let pre = in_pre || e.name == "pre";
                squeeze(&mut e.children, pre);
            }
            Node::Comment => {}
        }
    }
}

/// GitHub's `short_description_html` of a release body at `place` and whether it was cut: the
/// body rendered as GitHub Flavored Markdown, sanitized, with comments gone and runs of
/// whitespace outside code blocks made one space, linked as GitHub links mentions, issues,
/// commits, comparisons and advisories, without images that GitHub hosts or whose path holds the
/// repository's name, kept whole while its text, the
/// line breaks between elements included, is at most 200 characters, else cut at the text that
/// passes 197 with `…` and nothing after the 200th character, and written as libxml2 formats
/// HTML.
pub(crate) fn short_description(
    body: &str,
    place: &Place<'_>,
    lookup: &impl Lookup,
) -> (String, bool) {
    let html = tag_filter(&render::html(body, &options()));
    let mut nodes = dom::parse(&html);
    sanitize::clean(&mut nodes);
    trim_end(&mut nodes);
    drop_comments(&mut nodes);
    squeeze(&mut nodes, false);
    links::link(&mut nodes, place, lookup);
    let truncated = units(&nodes) > VISIBLE_CHARS && cut(&mut nodes, &mut 0);
    (dom::serialize(&nodes), truncated)
}
