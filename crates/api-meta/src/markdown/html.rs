use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use super::Settings;

const FILTERED: [&str; 9] = [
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
const ELEMENTS: [&str; 62] = [
    "a",
    "abbr",
    "b",
    "bdo",
    "blockquote",
    "br",
    "caption",
    "cite",
    "code",
    "dd",
    "del",
    "details",
    "dfn",
    "div",
    "dl",
    "dt",
    "em",
    "figcaption",
    "figure",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "i",
    "img",
    "ins",
    "kbd",
    "li",
    "mark",
    "ol",
    "p",
    "picture",
    "pre",
    "q",
    "rp",
    "rt",
    "ruby",
    "s",
    "samp",
    "small",
    "source",
    "span",
    "strike",
    "strong",
    "sub",
    "summary",
    "sup",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "time",
    "tr",
    "tt",
    "ul",
    "var",
    "wbr",
];
const VOID: [&str; 5] = ["br", "hr", "img", "source", "wbr"];
const ATTRIBUTES: [&str; 68] = [
    "abbr",
    "accept",
    "accept-charset",
    "accesskey",
    "action",
    "align",
    "alt",
    "axis",
    "border",
    "cellpadding",
    "cellspacing",
    "char",
    "charoff",
    "charset",
    "checked",
    "clear",
    "cols",
    "colspan",
    "color",
    "compact",
    "coords",
    "datetime",
    "dir",
    "disabled",
    "enctype",
    "for",
    "frame",
    "headers",
    "height",
    "hreflang",
    "hspace",
    "id",
    "ismap",
    "itemprop",
    "label",
    "lang",
    "maxlength",
    "media",
    "method",
    "multiple",
    "name",
    "nohref",
    "noshade",
    "nowrap",
    "open",
    "progress",
    "prompt",
    "readonly",
    "rev",
    "rows",
    "rowspan",
    "rules",
    "scope",
    "selected",
    "shape",
    "size",
    "span",
    "start",
    "summary",
    "tabindex",
    "title",
    "type",
    "usemap",
    "valign",
    "value",
    "vspace",
    "width",
    "longdesc",
];
const DIRECTED: [&str; 10] = ["p", "div", "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol"];
const SCHEMES: [&str; 4] = ["http", "https", "mailto", "xmpp"];

/// Appends `text` with `&`, `<` and `>` escaped, as GitHub writes text.
pub(crate) fn text(out: &mut String, text: &str) {
    let mut rest = text;
    while let Some(at) = rest.find(['&', '<', '>']) {
        out.push_str(&rest[..at]);
        out.push_str(match rest.as_bytes()[at] {
            b'&' => "&amp;",
            b'<' => "&lt;",
            _ => "&gt;",
        });
        rest = &rest[at + 1..];
    }
    out.push_str(rest);
}

/// Appends `value` as the value of an attribute.
pub(crate) fn attribute(out: &mut String, value: &str) {
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
}

/// Appends `url` as cmark writes a link destination: bytes outside the URL characters are
/// percent-encoded, and `&` and `'` are escaped.
pub(crate) fn href(out: &mut String, url: &str) {
    for byte in url.bytes() {
        match byte {
            b'&' => out.push_str("&amp;"),
            b'\'' => out.push_str("&#x27;"),
            b if b.is_ascii_alphanumeric() || b"-_.+!*(),%#@?=;:/$~".contains(&b) => {
                out.push(char::from(b));
            }
            b => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
}

/// Whether a link or an image may point to `url`: a relative address, or one of the schemes
/// that GitHub keeps.
pub(crate) fn allowed_url(url: &str) -> bool {
    let head = url.split(['/', '?', '#']).next().unwrap_or("");
    match head.split_once(':') {
        Some((scheme, _)) => SCHEMES.iter().any(|s| scheme.eq_ignore_ascii_case(s)),
        None => true,
    }
}

/// Whether an image, a `cite` or a `longdesc` may point to `url`: a relative address or a web
/// address, the schemes that GitHub keeps there.
fn allowed_source(url: &str) -> bool {
    let head = url.split(['/', '?', '#']).next().unwrap_or("");
    match head.split_once(':') {
        Some((scheme, _)) => ["http", "https"]
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s)),
        None => true,
    }
}

/// The rest of `text` after `prefix` in any case.
pub(crate) fn after_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.as_bytes().get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix.as_bytes())
        .then(|| &text[prefix.len()..])
}

fn host(url: &str) -> Option<&str> {
    let after = after_prefix(url, "https://")
        .or_else(|| after_prefix(url, "http://"))
        .or_else(|| url.strip_prefix("//"))?;
    let authority = after.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    Some(host.split(':').next().unwrap_or(host))
}

/// Whether `url` is an absolute address outside the server's own web host and its subdomains,
/// which GitHub marks `nofollow`.
pub(crate) fn foreign(url: &str, settings: &Settings<'_>) -> bool {
    let Some(host) = host(url) else {
        return false;
    };
    let own = self::host(settings.web).unwrap_or(settings.web);
    let host = host.to_ascii_lowercase();
    let own = own.to_ascii_lowercase();
    !(host == own
        || host
            .strip_suffix(&own)
            .is_some_and(|sub| sub.ends_with('.')))
}

/// Appends an image as GitHub frames one: inside a link to itself, unless a link holds it.
/// `attributes` are written as they are, with `src` between `attributes.0` and `attributes.1`.
pub(crate) fn image(
    out: &mut String,
    settings: &Settings<'_>,
    source: &str,
    attributes: (&str, &str),
    height: Option<&str>,
    linked: bool,
) {
    let shown = allowed_source(source);
    let mut address = String::new();
    if shown {
        href(&mut address, source);
    }
    if !linked {
        out.push_str("<a target=\"_blank\" rel=\"noopener noreferrer");
        if shown && foreign(source, settings) {
            out.push_str(" nofollow");
        }
        let _ = write!(out, "\" href=\"{address}\">");
    }
    out.push_str("<img");
    let written = if shown {
        format!(" src=\"{address}\"")
    } else {
        String::new()
    };
    out.push_str(attributes.0);
    out.push_str(&written);
    out.push_str(attributes.1);
    out.push_str(" style=\"max-width: 100%;");
    if let Some(height) = height.filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_digit()))
    {
        let _ = write!(out, " height: auto; max-height: {height}px;");
    }
    out.push_str("\">");
    if !linked {
        out.push_str("</a>");
    }
}

/// The value of a raw attribute with the five entities that an escaped value holds read back.
fn unescaped(value: &str) -> Cow<'_, str> {
    if !value.contains('&') {
        return Cow::Borrowed(value);
    }
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let entity = [
            ("&amp;", '&'),
            ("&lt;", '<'),
            ("&gt;", '>'),
            ("&quot;", '"'),
            ("&#39;", '\''),
        ]
        .into_iter()
        .find(|(name, _)| rest.starts_with(name));
        if let Some((name, character)) = entity {
            out.push(character);
            rest = &rest[name.len()..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Whether `source` is one `<img>` tag and nothing else, which GitHub puts in a paragraph.
pub(crate) fn lone_image(source: &str) -> bool {
    let source = source.trim();
    matches!(tag(source), Read::Tag(tag, length) if tag.name == "img" && length == source.len())
}

/// What the raw HTML of one document has left open.
#[derive(Default)]
pub(crate) struct Raw {
    open: Vec<String>,
    counts: HashMap<String, usize>,
}

impl Raw {
    /// Whether the text at this place is inside a raw `<a>` that was kept.
    pub(crate) fn in_anchor(&self) -> bool {
        self.counts.get("a").is_some_and(|open| *open > 0)
    }

    /// How many raw elements are open, a mark for [`Raw::close_to`].
    pub(crate) fn mark(&self) -> usize {
        self.open.len()
    }

    /// Closes the raw elements opened since `mark`, as an HTML parser ends them with the block
    /// that holds them.
    pub(crate) fn close_to(&mut self, out: &mut String, mark: usize) {
        while self.open.len() > mark {
            if let Some(name) = self.pop() {
                let _ = write!(out, "</{name}>");
            }
        }
    }

    fn push(&mut self, name: &str) {
        self.open.push(name.to_owned());
        *self.counts.entry(name.to_owned()).or_insert(0) += 1;
    }

    fn pop(&mut self) -> Option<String> {
        let name = self.open.pop()?;
        if let Some(count) = self.counts.get_mut(&name) {
            *count = count.saturating_sub(1);
        }
        Some(name)
    }

    fn innermost(&self, name: &str) -> Option<usize> {
        if self.counts.get(name).is_none_or(|open| *open == 0) {
            return None;
        }
        self.open.iter().rposition(|open| open == name)
    }
}

struct Tag<'a> {
    name: String,
    closing: bool,
    attributes: Vec<(String, Option<&'a str>)>,
    source: &'a str,
}

/// The place of the `>` that ends the tag whose attributes start `rest`, as an HTML tokenizer
/// finds it: the first one outside a quoted attribute value.
fn tag_end(rest: &str) -> Option<usize> {
    let mut quote = None;
    let mut assigned = false;
    for (at, byte) in rest.bytes().enumerate() {
        match (quote, byte) {
            (Some(open), _) if byte == open => quote = None,
            (None, b'>') => return Some(at),
            (None, b'"' | b'\'') if assigned => quote = Some(byte),
            _ => {}
        }
        if quote.is_none() && !byte.is_ascii_whitespace() {
            assigned = byte == b'=';
        }
    }
    None
}

enum Read<'a> {
    /// A whole tag and its length.
    Tag(Tag<'a>, usize),
    /// A `<` that starts no tag.
    Text,
    /// A tag that the source never ends.
    Unfinished,
}

fn tag(source: &str) -> Read<'_> {
    let Some(rest) = source.strip_prefix('<') else {
        return Read::Text;
    };
    let (closing, rest) = rest.strip_prefix('/').map_or((false, rest), |r| (true, r));
    let name_end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(rest.len());
    if name_end == 0 || !rest.as_bytes()[0].is_ascii_alphabetic() {
        return Read::Text;
    }
    let Some(end) = tag_end(&rest[name_end..]).map(|end| end + name_end) else {
        return Read::Unfinished;
    };
    let name = rest[..name_end].to_ascii_lowercase();
    let inside = &rest[..end];
    let bytes = inside.as_bytes();
    let mut at = name_end;
    let mut attributes = Vec::new();
    let mut seen = HashSet::new();
    loop {
        while bytes
            .get(at)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/')
        {
            at += 1;
        }
        if at >= bytes.len() {
            break;
        }
        let start = at;
        at += 1;
        while bytes
            .get(at)
            .is_some_and(|b| !b.is_ascii_whitespace() && !matches!(b, b'=' | b'/'))
        {
            at += 1;
        }
        while !inside.is_char_boundary(at) {
            at += 1;
        }
        let key = inside[start..at].to_ascii_lowercase();
        let mut after = at;
        while bytes.get(after).is_some_and(u8::is_ascii_whitespace) {
            after += 1;
        }
        if bytes.get(after) != Some(&b'=') {
            if seen.insert(key.clone()) {
                attributes.push((key, None));
            }
            continue;
        }
        at = after + 1;
        while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        let quoted = bytes
            .get(at)
            .filter(|b| matches!(b, b'"' | b'\''))
            .and_then(|quote| {
                let close = inside[at + 1..].find(char::from(*quote))? + at + 1;
                Some((&inside[at + 1..close], close + 1))
            });
        let (value, next) = quoted.unwrap_or_else(|| {
            let close = inside[at..]
                .find(|c: char| c.is_ascii_whitespace())
                .map_or(inside.len(), |e| e + at);
            (&inside[at..close], close)
        });
        at = next;
        if seen.insert(key.clone()) {
            attributes.push((key, Some(value)));
        }
    }
    let length = source.len() - rest.len() + end + 1;
    Read::Tag(
        Tag {
            name,
            closing,
            attributes,
            source: &source[..length],
        },
        length,
    )
}

fn skipped(source: &str) -> Option<usize> {
    if let Some(comment) = source.strip_prefix("<!--") {
        return Some(comment.find("-->").map_or(source.len(), |end| end + 7));
    }
    if source.starts_with("<!") || source.starts_with("<?") {
        return Some(source.find('>').map_or(source.len(), |end| end + 1));
    }
    None
}

fn opening(out: &mut String, tag: &Tag<'_>, settings: &Settings<'_>, raw: &mut Raw, linked: bool) {
    let name = tag.name.as_str();
    let value = |key: &str| {
        tag.attributes
            .iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| *v)
    };
    let mut kept = String::new();
    let mut directed = false;
    let mut named = false;
    let mut source_at = None;
    for (key, value) in &tag.attributes {
        let own = match name {
            "a" => key == "href",
            "img" => key == "src",
            "source" => key == "srcset",
            "div" => key == "itemscope" || key == "itemtype",
            "blockquote" | "del" | "ins" | "q" => key == "cite",
            _ => false,
        };
        let refused = match key.as_str() {
            "href" => !value.is_some_and(|url| allowed_url(&unescaped(url))),
            "cite" => !value.is_some_and(|url| allowed_source(&unescaped(url))),
            "longdesc" => {
                name != "img" || !value.is_some_and(|url| allowed_source(&unescaped(url)))
            }
            _ => false,
        };
        if name == "img" && key == "src" {
            source_at.get_or_insert(kept.len());
            continue;
        }
        if !own && !ATTRIBUTES.contains(&key.as_str()) || refused {
            continue;
        }
        directed |= key == "dir";
        let _ = write!(kept, " {key}=\"");
        match (key.as_str(), value) {
            ("href", Some(v)) => href(&mut kept, &unescaped(v)),
            ("id" | "name", Some(v)) => {
                named = true;
                kept.push_str("user-content-");
                attribute(&mut kept, &unescaped(v));
            }
            (_, Some(v)) => attribute(&mut kept, &unescaped(v)),
            (_, None) => {}
        }
        kept.push('"');
    }
    match name {
        "a" => {
            let target = value("href").map(unescaped).filter(|url| allowed_url(url));
            if target.is_none() && !named {
                return;
            }
            raw.push(name);
            out.push_str("<a");
            out.push_str(&kept);
            if target.is_some_and(|url| foreign(&url, settings)) {
                out.push_str(" rel=\"nofollow\"");
            }
            out.push('>');
        }
        "img" => image(
            out,
            settings,
            &unescaped(value("src").unwrap_or("")),
            kept.split_at(source_at.unwrap_or(0)),
            value("height"),
            linked || raw.in_anchor(),
        ),
        _ => {
            if name == "table" && (settings.gfm || settings.page) {
                out.push_str("<markdown-accessiblity-table>");
            }
            if name == "table" && settings.gfm {
                kept.push_str(" role=\"table\"");
            }
            if matches!(name, "code" | "pre") && settings.gfm {
                kept.push_str(" class=\"notranslate\"");
            }
            if settings.context && !directed && DIRECTED.contains(&name) {
                kept.push_str(" dir=\"auto\"");
            }
            if name == "picture" {
                out.push_str("<themed-picture data-catalyst-inline=\"true\">");
            }
            let _ = write!(out, "<{name}{kept}>");
            if !VOID.contains(&name) {
                raw.push(name);
            }
        }
    }
}

/// Appends the raw HTML `source` of a document as GitHub's sanitizer leaves it: the elements
/// and attributes of its allow list, with comments and every other tag dropped. `linked` says
/// whether a Markdown link holds this place.
pub(crate) fn sanitize(
    out: &mut String,
    source: &str,
    settings: &Settings<'_>,
    raw: &mut Raw,
    linked: bool,
) {
    let mut rest = source;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(length) = skipped(rest) {
            rest = &rest[length..];
            continue;
        }
        let (tag, length) = match tag(rest) {
            Read::Tag(tag, length) => (tag, length),
            Read::Text => {
                out.push_str("&lt;");
                rest = &rest[1..];
                continue;
            }
            Read::Unfinished => {
                text(out, rest);
                return;
            }
        };
        rest = &rest[length..];
        let name = tag.name.as_str();
        if FILTERED.contains(&name) {
            text(out, tag.source);
        } else if ELEMENTS.contains(&name) && !tag.closing {
            opening(out, &tag, settings, raw, linked);
        } else if let Some(at) = raw.innermost(name) {
            raw.close_to(out, at + 1);
            raw.pop();
            let _ = write!(out, "</{name}>");
            if name == "table" && (settings.gfm || settings.page) {
                out.push_str("</markdown-accessiblity-table>");
            }
            if name == "picture" {
                out.push_str("</themed-picture>");
            }
        }
    }
    out.push_str(rest);
}
