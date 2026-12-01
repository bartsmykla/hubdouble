use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use super::{Settings, inline};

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
const ELEMENTS: [&str; 59] = [
    "a",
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
    "tr",
    "tt",
    "ul",
    "var",
];
const VOID: [&str; 4] = ["br", "hr", "img", "source"];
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
const MAX_REFERENCE_BYTES: usize = 34;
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
    source: Option<&str>,
    attributes: (&str, &str),
    height: Option<&str>,
    frame: Frame,
) {
    let source = source.filter(|address| allowed_source(address));
    let shown = source.is_some();
    let mut address = String::new();
    if let Some(source) = source {
        href(&mut address, source);
    }
    if frame == Frame::Own {
        out.push_str("<a target=\"_blank\" rel=\"noopener noreferrer");
        if source.is_some_and(|source| foreign(source, settings)) {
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
    if frame == Frame::Bare {
        out.push('>');
        return;
    }
    out.push_str(" style=\"max-width: 100%;");
    if let Some(height) = height.filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_digit()))
    {
        let _ = write!(out, " height: auto; max-height: {height}px;");
    }
    out.push_str("\">");
    if frame == Frame::Own {
        out.push_str("</a>");
    }
}

/// What stands around an image.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Frame {
    /// A link to the image itself, where no link holds it.
    Own,
    /// The link that already holds it.
    Linked,
    /// Nothing, and no style: an image of a `picture` in `gfm` mode.
    Bare,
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
        let named = [
            ("&amp;", '&'),
            ("&lt;", '<'),
            ("&gt;", '>'),
            ("&quot;", '"'),
        ]
        .into_iter()
        .find(|(name, _)| rest.starts_with(name))
        .map(|(name, character)| (name.len(), character));
        if let Some((length, character)) = named.or_else(|| numbered(rest)) {
            out.push(character);
            rest = &rest[length..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// The length and the character of the numeric character reference that starts `text`, such as
/// `&#38;` or `&#x26;`, with U+FFFD for a number that is no character.
fn numbered(text: &str) -> Option<(usize, char)> {
    let digits = text.strip_prefix("&#")?;
    let (radix, digits) = match digits.strip_prefix(['x', 'X']) {
        Some(hex) => (16, hex),
        None => (10, digits),
    };
    let end = digits.bytes().take(9).position(|b| b == b';')?;
    if end == 0 {
        return None;
    }
    let code = u32::from_str_radix(&digits[..end], radix).ok()?;
    let character = char::from_u32(code)
        .filter(|c| *c != '\0')
        .unwrap_or(char::REPLACEMENT_CHARACTER);
    Some((text.len() - digits.len() + end + 1, character))
}

/// Whether `source` is one `<img>` tag and nothing else, which GitHub puts in a paragraph.
pub(crate) fn lone_image(source: &str) -> bool {
    let source = source.trim();
    matches!(tag(source), Read::Tag(tag, length) if tag.name == "img" && length == source.len())
}

/// What the raw HTML of one document has left open.
#[derive(Default)]
pub(crate) struct Raw {
    open: Vec<(String, &'static str)>,
    counts: HashMap<String, usize>,
}

impl Raw {
    /// Whether the text at this place is inside a raw `<a>` that was kept.
    pub(crate) fn in_anchor(&self) -> bool {
        self.holds("a")
    }

    /// Whether the text at this place is inside raw `code` or `pre`, which no filter reads.
    pub(crate) fn in_code(&self) -> bool {
        self.holds("code") || self.holds("pre")
    }

    fn holds(&self, name: &str) -> bool {
        self.counts.get(name).is_some_and(|open| *open > 0)
    }

    /// How many raw elements are open, a mark for [`Raw::close_to`].
    pub(crate) fn mark(&self) -> usize {
        self.open.len()
    }

    /// Closes the raw elements opened since `mark`, as an HTML parser ends them with the block
    /// that holds them.
    pub(crate) fn close_to(&mut self, out: &mut String, mark: usize) {
        while self.open.len() > mark {
            if let Some((name, frame)) = self.pop() {
                let _ = write!(out, "</{name}>{frame}");
            }
        }
    }

    fn push(&mut self, name: &str, frame: &'static str) {
        self.open.push((name.to_owned(), frame));
        *self.counts.entry(name.to_owned()).or_insert(0) += 1;
    }

    fn pop(&mut self) -> Option<(String, &'static str)> {
        let (name, frame) = self.open.pop()?;
        if let Some(count) = self.counts.get_mut(&name) {
            *count = count.saturating_sub(1);
        }
        Some((name, frame))
    }

    fn innermost(&self, name: &str) -> Option<usize> {
        if self.counts.get(name).is_none_or(|open| *open == 0) {
            return None;
        }
        self.open.iter().rposition(|(open, _)| open == name)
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

struct Kept {
    attributes: String,
    directed: bool,
    named: bool,
    source_at: Option<usize>,
}

/// The attributes of `tag` that the allow list keeps, written again with escaped values.
fn kept(tag: &Tag<'_>) -> Kept {
    let name = tag.name.as_str();
    let mut kept = Kept {
        attributes: String::new(),
        directed: false,
        named: false,
        source_at: None,
    };
    let out = &mut kept.attributes;
    for (key, value) in &tag.attributes {
        let own = match name {
            "a" => key == "href",
            "div" => key == "itemscope" || key == "itemtype",
            "blockquote" | "del" | "ins" | "q" => key == "cite",
            _ => false,
        };
        if name == "source" && key == "srcset" {
            let first = value
                .map(unescaped)
                .and_then(|all| all.split([',', ' ']).next().map(str::to_owned))
                .filter(|address| !address.is_empty() && allowed_source(address));
            if let Some(first) = first {
                out.push_str(" srcset=\"");
                attribute(out, &first);
                out.push('"');
            }
            continue;
        }
        if name == "img" && key == "src" {
            kept.source_at.get_or_insert(out.len());
            continue;
        }
        let refused = match key.as_str() {
            "href" => !value.is_some_and(|url| allowed_url(&unescaped(url))),
            "cite" => !value.is_some_and(|url| allowed_source(&unescaped(url))),
            "longdesc" => {
                name != "img" || !value.is_some_and(|url| allowed_source(&unescaped(url)))
            }
            _ => false,
        };
        if !own && !ATTRIBUTES.contains(&key.as_str()) || refused {
            continue;
        }
        kept.directed |= key == "dir";
        let _ = write!(out, " {key}=\"");
        match (key.as_str(), value) {
            ("href", Some(v)) => href(out, &unescaped(v)),
            ("id" | "name", Some(v)) => {
                kept.named = true;
                out.push_str("user-content-");
                attribute(out, &unescaped(v));
            }
            (_, Some(v)) => attribute(out, &unescaped(v)),
            (_, None) => {}
        }
        out.push('"');
    }
    kept
}

fn opening(out: &mut String, tag: &Tag<'_>, settings: &Settings<'_>, raw: &mut Raw, linked: bool) {
    let name = tag.name.as_str();
    let value = |key: &str| {
        tag.attributes
            .iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| *v)
    };
    let Kept {
        attributes: mut kept,
        directed,
        named,
        source_at,
    } = kept(tag);
    match name {
        "a" => {
            let target = value("href").map(unescaped).filter(|url| allowed_url(url));
            if target.is_none() && !named {
                return;
            }
            raw.push(name, "");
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
            value("src").map(unescaped).as_deref(),
            kept.split_at(source_at.unwrap_or(0)),
            value("height"),
            if settings.gfm && raw.holds("picture") {
                Frame::Bare
            } else if linked || raw.in_anchor() {
                Frame::Linked
            } else {
                Frame::Own
            },
        ),
        _ => {
            let mut frame = "";
            if name == "table" && (settings.gfm || settings.page) {
                out.push_str("<markdown-accessiblity-table>");
                frame = "</markdown-accessiblity-table>";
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
                frame = "</themed-picture>";
            }
            let _ = write!(out, "<{name}{kept}>");
            if !VOID.contains(&name) {
                raw.push(name, frame);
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
        between(out, &rest[..at], settings, raw, linked);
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
            raw.close_to(out, at);
        }
    }
    between(out, rest, settings, raw, linked);
}

/// Appends the text between two raw tags of a block. GitHub's filters read it as they read any
/// text outside code and links: bare addresses in the default mode, mentions and references in
/// `gfm` mode, and emoji names in both. They read the text that its character references
/// stand for, and a reference that names no character of [`unescaped`] stays as it is written.
fn between(out: &mut String, source: &str, settings: &Settings<'_>, raw: &Raw, linked: bool) {
    if linked || raw.in_anchor() || raw.in_code() {
        out.push_str(source);
        return;
    }
    let mut read = String::new();
    let mut rest = source;
    while let Some(at) = rest.find('&') {
        read.push_str(&rest[..at]);
        rest = &rest[at..];
        let escaped_reference = rest
            .strip_prefix("&amp;")
            .is_some_and(|after| reference(after.as_bytes()).is_some());
        let length = if escaped_reference {
            read.push_str("&amp;");
            "&amp;".len()
        } else {
            let length = reference(&rest.as_bytes()[1..]).map_or(1, |length| length + 1);
            read.push_str(&unescaped(&rest[..length]));
            length
        };
        rest = &rest[length..];
    }
    read.push_str(rest);
    inline::between_tags(out, &read, settings);
}

/// The length of the name and the `;` of a character reference whose `&` stands before
/// `after`, or none when `after` starts no reference.
pub(crate) fn reference(after: &[u8]) -> Option<usize> {
    let name = after
        .iter()
        .take(MAX_REFERENCE_BYTES)
        .position(|b| !(b.is_ascii_alphanumeric() || *b == b'#'))?;
    (name > 0 && after[name] == b';').then_some(name + 1)
}

/// Appends `text` as [`text`] does, but with each character reference in it left as it is.
pub(crate) fn text_with_references(out: &mut String, text: &str) {
    let mut rest = text;
    while let Some(at) = rest.find(['&', '<', '>']) {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        match rest.as_bytes()[at] {
            b'&' if reference(after.as_bytes()).is_some() => out.push('&'),
            b'&' => out.push_str("&amp;"),
            b'<' => out.push_str("&lt;"),
            _ => out.push_str("&gt;"),
        }
        rest = after;
    }
    out.push_str(rest);
}
