use std::collections::HashSet;

const MAX_OPEN: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Node {
    Element(Element),
    Text(String),
    Comment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Element {
    pub(super) name: String,
    pub(super) attrs: Vec<(String, String)>,
    pub(super) children: Vec<Node>,
}

impl Element {
    pub(super) fn new(name: &str, attrs: &[(&str, &str)], children: Vec<Node>) -> Self {
        Self {
            name: name.to_owned(),
            attrs: attrs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            children,
        }
    }

    pub(super) fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub(super) fn text(&self) -> String {
        let mut out = String::new();
        collect_text(&self.children, &mut out);
        out
    }
}

fn collect_text(nodes: &[Node], out: &mut String) {
    for node in nodes {
        match node {
            Node::Text(t) => out.push_str(t),
            Node::Element(e) => collect_text(&e.children, out),
            Node::Comment => {}
        }
    }
}

const VOID: [&str; 19] = [
    "area", "base", "basefont", "bgsound", "br", "col", "embed", "frame", "hr", "img", "input",
    "isindex", "keygen", "link", "meta", "param", "source", "track", "wbr",
];
const RAW_TEXT: [&str; 9] = [
    "script",
    "style",
    "xmp",
    "iframe",
    "noembed",
    "noframes",
    "plaintext",
    "title",
    "textarea",
];
const ESCAPABLE_RAW_TEXT: [&str; 2] = ["title", "textarea"];
const CLOSES_P: [&str; 25] = [
    "address",
    "blockquote",
    "center",
    "details",
    "dir",
    "div",
    "dl",
    "fieldset",
    "figure",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "menu",
    "ol",
    "p",
    "pre",
    "section",
    "summary",
    "table",
    "ul",
];
const INLINE: [&str; 39] = [
    "a", "abbr", "acronym", "applet", "b", "basefont", "bdo", "big", "br", "button", "cite",
    "code", "del", "dfn", "em", "embed", "font", "i", "iframe", "img", "input", "ins", "kbd",
    "label", "map", "object", "q", "s", "samp", "script", "select", "small", "span", "strike",
    "strong", "sub", "sup", "textarea", "tt",
];
const BLOCK: [&str; 46] = [
    "address",
    "area",
    "base",
    "blockquote",
    "body",
    "caption",
    "center",
    "col",
    "colgroup",
    "dd",
    "dir",
    "div",
    "dl",
    "dt",
    "fieldset",
    "form",
    "frame",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "hr",
    "html",
    "isindex",
    "legend",
    "li",
    "link",
    "menu",
    "meta",
    "noframes",
    "noscript",
    "ol",
    "optgroup",
    "option",
    "p",
    "param",
    "pre",
    "style",
    "table",
    "tbody",
    "td",
    "tfoot",
];
const MORE_BLOCK: [&str; 5] = ["th", "thead", "title", "tr", "ul"];
const BOOLEAN_ATTRS: [&str; 13] = [
    "checked", "compact", "declare", "defer", "disabled", "ismap", "multiple", "nohref",
    "noresize", "noshade", "nowrap", "readonly", "selected",
];

fn known_block(name: &str) -> bool {
    BLOCK.contains(&name) || MORE_BLOCK.contains(&name)
}

fn known_inline(name: &str) -> bool {
    INLINE.contains(&name) || matches!(name, "u" | "var")
}

/// The HTML `html` parsed into nodes the way an HTML parser recovers: unknown entities stay
/// literal, an end tag closes up to its open element or is ignored, open elements close at the
/// end, and a start tag inside 255 open elements ends the parse there, as libxml2 halts when
/// more than 256 nodes, its `html` and `body` included, would be open.
pub(super) fn parse(html: &str) -> Vec<Node> {
    let mut stack = vec![Element::new("", &[], Vec::new())];
    let mut rest = html;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = after
                .strip_prefix('>')
                .or_else(|| after.strip_prefix("->"))
                .unwrap_or_else(|| comment_end(after));
            if let Some(parent) = stack.last_mut() {
                parent.children.push(Node::Comment);
            }
        } else if rest.starts_with("<!") || rest.starts_with("<?") {
            rest = rest.find('>').map_or("", |at| &rest[at + 1..]);
        } else if let Some((name, after)) = end_tag(rest) {
            if !in_select(&stack) || matches!(name.as_str(), "select" | "option" | "optgroup") {
                close(&mut stack, &name);
            }
            rest = after;
        } else if let Some((element, after)) = start_tag(rest) {
            rest = after;
            if in_select(&stack) {
                match element.name.as_str() {
                    "option" | "optgroup" | "script" | "style" => {}
                    "select" => {
                        close(&mut stack, "select");
                        continue;
                    }
                    "input" | "keygen" | "textarea" => close(&mut stack, "select"),
                    _ => continue,
                }
                if matches!(element.name.as_str(), "option" | "optgroup") {
                    if stack.last().is_some_and(|e| e.name == "option") {
                        pop(&mut stack);
                    }
                    if element.name == "optgroup"
                        && stack.last().is_some_and(|e| e.name == "optgroup")
                    {
                        pop(&mut stack);
                    }
                }
            }
            open(&mut stack, element, &mut rest);
        } else {
            let skip = usize::from(rest.starts_with('<'));
            let end = rest[skip..].find('<').map_or(rest.len(), |at| at + skip);
            push_text(&mut stack, &decode(&rest[..end]));
            rest = &rest[end..];
        }
    }
    while stack.len() > 1 {
        pop(&mut stack);
    }
    stack.pop().map_or_else(Vec::new, |root| root.children)
}

fn comment_end(after: &str) -> &str {
    let mut from = 0;
    while let Some(at) = after[from..].find("--") {
        let dashes = from + at;
        let tail = &after[dashes + 2..];
        if let Some(rest) = tail.strip_prefix('>') {
            return rest;
        }
        if let Some(rest) = tail.strip_prefix("!>") {
            return rest;
        }
        from = dashes + 1;
    }
    ""
}

fn in_select(stack: &[Element]) -> bool {
    stack.iter().any(|e| e.name == "select")
}

fn raw_text_end(rest: &str, name: &str) -> usize {
    let mut from = 0;
    while let Some(at) = rest[from..].find("</") {
        let tag = from + at + 2;
        if rest
            .get(tag..tag + name.len())
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
            && rest
                .as_bytes()
                .get(tag + name.len())
                .is_some_and(|b| matches!(b, b'\t' | b'\n' | b'\x0c' | b'\r' | b' ' | b'/' | b'>'))
        {
            return tag - 2;
        }
        from = tag;
    }
    rest.len()
}

fn open(stack: &mut Vec<Element>, element: Element, rest: &mut &str) {
    if stack.len() > MAX_OPEN {
        *rest = "";
        return;
    }
    let name = element.name.clone();
    if CLOSES_P.contains(&name.as_str()) && stack.last().is_some_and(|e| e.name == "p") {
        pop(stack);
    }
    if matches!(name.as_str(), "li" | "dt" | "dd" | "tr" | "td" | "th") {
        let siblings: &[&str] = match name.as_str() {
            "li" => &["li"],
            "dt" | "dd" => &["dt", "dd"],
            "tr" => &["tr"],
            _ => &["td", "th"],
        };
        let walls: &[&str] = match name.as_str() {
            "li" => &["ul", "ol", "menu", "dir"],
            "dt" | "dd" => &["dl"],
            "tr" => &["table", "thead", "tbody", "tfoot"],
            _ => &["tr", "table"],
        };
        if let Some(at) = stack
            .iter()
            .rposition(|e| siblings.contains(&e.name.as_str()) || walls.contains(&e.name.as_str()))
            .filter(|at| siblings.contains(&stack[*at].name.as_str()))
        {
            while stack.len() > at {
                pop(stack);
            }
        }
    }
    if RAW_TEXT.contains(&name.as_str()) {
        let end = if name == "plaintext" {
            rest.len()
        } else {
            raw_text_end(rest, &name)
        };
        let mut element = element;
        if end > 0 {
            let text = if ESCAPABLE_RAW_TEXT.contains(&name.as_str()) {
                decode(&rest[..end])
            } else {
                rest[..end].to_owned()
            };
            element.children.push(Node::Text(text));
        }
        *rest = rest[end..].find('>').map_or("", |at| &rest[end + at + 1..]);
        if let Some(parent) = stack.last_mut() {
            parent.children.push(Node::Element(element));
        }
        return;
    }
    if VOID.contains(&name.as_str()) {
        if let Some(parent) = stack.last_mut() {
            parent.children.push(Node::Element(element));
        }
        return;
    }
    if name == "tr" && stack.last().is_some_and(|e| e.name == "table") {
        stack.push(Element::new("tbody", &[], Vec::new()));
    }
    stack.push(element);
    if name == "pre"
        && let Some(after) = rest.strip_prefix('\n')
    {
        *rest = after;
    }
}

fn close(stack: &mut Vec<Element>, name: &str) {
    if let Some(at) = stack.iter().skip(1).rposition(|e| e.name == name) {
        while stack.len() > at + 1 {
            pop(stack);
        }
    }
}

fn pop(stack: &mut Vec<Element>) {
    if let Some(done) = stack.pop()
        && let Some(parent) = stack.last_mut()
    {
        parent.children.push(Node::Element(done));
    }
}

fn push_text(stack: &mut [Element], text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(parent) = stack.last_mut() {
        if let Some(Node::Text(last)) = parent.children.last_mut() {
            last.push_str(text);
        } else {
            parent.children.push(Node::Text(text.to_owned()));
        }
    }
}

fn tag_name(s: &str) -> Option<(String, &str)> {
    let first = s.chars().next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let end = s
        .find(['\t', '\n', '\x0c', '\r', ' ', '/', '>'])
        .unwrap_or(s.len());
    Some((s[..end].to_ascii_lowercase(), &s[end..]))
}

fn end_tag(s: &str) -> Option<(String, &str)> {
    let (name, after) = tag_name(s.strip_prefix("</")?)?;
    let end = after.find('>').map_or(after.len(), |at| at + 1);
    Some((name, &after[end..]))
}

fn start_tag(s: &str) -> Option<(Element, &str)> {
    let (name, mut rest) = tag_name(s.strip_prefix('<')?)?;
    let mut attrs: Vec<(String, String)> = Vec::new();
    let mut seen = HashSet::new();
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        if rest.is_empty() {
            break;
        }
        if let Some(after) = rest.strip_prefix('>') {
            return Some((
                Element {
                    name,
                    attrs,
                    children: Vec::new(),
                },
                after,
            ));
        }
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || matches!(c, '/' | '>' | '='))
            .unwrap_or(rest.len())
            .max(1);
        let key = rest[..end].to_ascii_lowercase();
        rest = rest[end..].trim_start_matches(|c: char| c.is_ascii_whitespace());
        let mut value = String::new();
        if let Some(after) = rest.strip_prefix('=') {
            rest = after.trim_start_matches(|c: char| c.is_ascii_whitespace());
            let (raw, after) = if let Some(q @ ('"' | '\'')) = rest.chars().next() {
                let body = &rest[1..];
                let end = body.find(q).unwrap_or(body.len());
                (&body[..end], body.get(end + 1..).unwrap_or(""))
            } else {
                let end = rest
                    .find(|c: char| c.is_ascii_whitespace() || c == '>')
                    .unwrap_or(rest.len());
                (&rest[..end], &rest[end..])
            };
            value = decode(raw);
            rest = after;
        }
        if seen.insert(key.clone()) {
            attrs.push((key, value));
        }
    }
    Some((
        Element {
            name,
            attrs,
            children: Vec::new(),
        },
        rest,
    ))
}

const LATIN1: [&str; 96] = [
    "nbsp", "iexcl", "cent", "pound", "curren", "yen", "brvbar", "sect", "uml", "copy", "ordf",
    "laquo", "not", "shy", "reg", "macr", "deg", "plusmn", "sup2", "sup3", "acute", "micro",
    "para", "middot", "cedil", "sup1", "ordm", "raquo", "frac14", "frac12", "frac34", "iquest",
    "Agrave", "Aacute", "Acirc", "Atilde", "Auml", "Aring", "AElig", "Ccedil", "Egrave", "Eacute",
    "Ecirc", "Euml", "Igrave", "Iacute", "Icirc", "Iuml", "ETH", "Ntilde", "Ograve", "Oacute",
    "Ocirc", "Otilde", "Ouml", "times", "Oslash", "Ugrave", "Uacute", "Ucirc", "Uuml", "Yacute",
    "THORN", "szlig", "agrave", "aacute", "acirc", "atilde", "auml", "aring", "aelig", "ccedil",
    "egrave", "eacute", "ecirc", "euml", "igrave", "iacute", "icirc", "iuml", "eth", "ntilde",
    "ograve", "oacute", "ocirc", "otilde", "ouml", "divide", "oslash", "ugrave", "uacute", "ucirc",
    "uuml", "yacute", "thorn", "yuml",
];
const GREEK_UPPER: [&str; 24] = [
    "Alpha", "Beta", "Gamma", "Delta", "Epsilon", "Zeta", "Eta", "Theta", "Iota", "Kappa",
    "Lambda", "Mu", "Nu", "Xi", "Omicron", "Pi", "Rho", "", "Sigma", "Tau", "Upsilon", "Phi",
    "Chi", "Psi",
];
const GREEK_LOWER: [&str; 25] = [
    "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta", "iota", "kappa",
    "lambda", "mu", "nu", "xi", "omicron", "pi", "rho", "sigmaf", "sigma", "tau", "upsilon", "phi",
    "chi", "psi", "omega",
];
const OTHER_ENTITIES: [(&str, u32); 106] = [
    ("quot", 34),
    ("amp", 38),
    ("apos", 39),
    ("lt", 60),
    ("gt", 62),
    ("OElig", 338),
    ("oelig", 339),
    ("Scaron", 352),
    ("scaron", 353),
    ("Yuml", 376),
    ("fnof", 402),
    ("circ", 710),
    ("tilde", 732),
    ("Omega", 937),
    ("thetasym", 977),
    ("upsih", 978),
    ("piv", 982),
    ("ensp", 8194),
    ("emsp", 8195),
    ("thinsp", 8201),
    ("zwnj", 8204),
    ("zwj", 8205),
    ("lrm", 8206),
    ("rlm", 8207),
    ("ndash", 8211),
    ("mdash", 8212),
    ("lsquo", 8216),
    ("rsquo", 8217),
    ("sbquo", 8218),
    ("ldquo", 8220),
    ("rdquo", 8221),
    ("bdquo", 8222),
    ("dagger", 8224),
    ("Dagger", 8225),
    ("bull", 8226),
    ("hellip", 8230),
    ("permil", 8240),
    ("prime", 8242),
    ("Prime", 8243),
    ("lsaquo", 8249),
    ("rsaquo", 8250),
    ("oline", 8254),
    ("frasl", 8260),
    ("euro", 8364),
    ("image", 8465),
    ("weierp", 8472),
    ("real", 8476),
    ("trade", 8482),
    ("alefsym", 8501),
    ("larr", 8592),
    ("uarr", 8593),
    ("rarr", 8594),
    ("darr", 8595),
    ("harr", 8596),
    ("crarr", 8629),
    ("lArr", 8656),
    ("uArr", 8657),
    ("rArr", 8658),
    ("dArr", 8659),
    ("hArr", 8660),
    ("forall", 8704),
    ("part", 8706),
    ("exist", 8707),
    ("empty", 8709),
    ("nabla", 8711),
    ("isin", 8712),
    ("notin", 8713),
    ("ni", 8715),
    ("prod", 8719),
    ("sum", 8721),
    ("minus", 8722),
    ("lowast", 8727),
    ("radic", 8730),
    ("prop", 8733),
    ("infin", 8734),
    ("ang", 8736),
    ("and", 8743),
    ("or", 8744),
    ("cap", 8745),
    ("cup", 8746),
    ("int", 8747),
    ("there4", 8756),
    ("sim", 8764),
    ("cong", 8773),
    ("asymp", 8776),
    ("ne", 8800),
    ("equiv", 8801),
    ("le", 8804),
    ("ge", 8805),
    ("sub", 8834),
    ("sup", 8835),
    ("nsub", 8836),
    ("sube", 8838),
    ("supe", 8839),
    ("oplus", 8853),
    ("otimes", 8855),
    ("perp", 8869),
    ("sdot", 8901),
    ("lceil", 8968),
    ("rceil", 8969),
    ("lfloor", 8970),
    ("rfloor", 8971),
    ("lang", 9001),
    ("rang", 9002),
    ("loz", 9674),
    ("spades", 9824),
];
const SUITS: [(&str, u32); 3] = [("clubs", 9827), ("hearts", 9829), ("diams", 9830)];

fn named(name: &str) -> Option<char> {
    let offset = |table: &[&str], base: u32| {
        table
            .iter()
            .position(|n| !n.is_empty() && *n == name)
            .and_then(|at| u32::try_from(at).ok())
            .and_then(|at| char::from_u32(base + at))
    };
    offset(&LATIN1, 160)
        .or_else(|| offset(&GREEK_UPPER, 913))
        .or_else(|| offset(&GREEK_LOWER, 945))
        .or_else(|| {
            OTHER_ENTITIES
                .iter()
                .chain(SUITS.iter())
                .find(|(n, _)| *n == name)
                .and_then(|(_, c)| char::from_u32(*c))
        })
}

fn entity(s: &str) -> Option<(char, usize)> {
    let body = s.strip_prefix('&')?;
    let end = body
        .find([';', '&'])
        .filter(|at| body[*at..].starts_with(';'))?;
    let name = &body[..end];
    let c = if let Some(num) = name.strip_prefix('#') {
        let code = match num.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => num.parse().ok()?,
        };
        char::from_u32(code).filter(|c| *c != '\0')?
    } else {
        named(name)?
    };
    Some((c, end + 2))
}

fn decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some((c, len)) = entity(rest) {
            out.push(c);
            rest = &rest[len..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

fn escape_text(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
}

fn escape_uri(out: &mut String, value: &str) {
    for b in value.trim_start_matches([' ', '\t', '\n', '\r']).bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()\"#$%&+,/:;<=>?@[\\]^`{|}".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(b"0123456789ABCDEF"[usize::from(b >> 4)]));
            out.push(char::from(b"0123456789ABCDEF"[usize::from(b & 15)]));
        }
    }
}

fn write_attr(out: &mut String, element: &str, key: &str, value: &str) {
    out.push(' ');
    out.push_str(key);
    if value.is_empty() && BOOLEAN_ATTRS.contains(&key) {
        return;
    }
    let mut escaped = String::with_capacity(value.len());
    escape_text(&mut escaped, value);
    if matches!(key, "href" | "action" | "src") || (key == "name" && element == "a") {
        let uri = std::mem::take(&mut escaped);
        escape_uri(&mut escaped, &uri);
    }
    out.push('=');
    if escaped.contains('"') {
        if escaped.contains('\'') {
            out.push('"');
            out.push_str(&escaped.replace('"', "&quot;"));
            out.push('"');
        } else {
            out.push('\'');
            out.push_str(&escaped);
            out.push('\'');
        }
    } else {
        out.push('"');
        out.push_str(&escaped);
        out.push('"');
    }
}

/// The nodes written the way libxml2 formats HTML: a line break after the start tag of a block
/// element whose first child is an element, before its end tag when its last child is an
/// element, and after it when an element follows inside an element other than `p` and `pre`.
pub(super) fn serialize(nodes: &[Node]) -> String {
    let mut out = String::new();
    write_nodes(&mut out, nodes, None);
    out
}

fn write_nodes(out: &mut String, nodes: &[Node], parent: Option<&str>) {
    for (at, node) in nodes.iter().enumerate() {
        match node {
            Node::Text(t) => {
                if parent.is_some_and(|p| RAW_TEXT.contains(&p)) {
                    out.push_str(t);
                } else {
                    escape_text(out, t);
                }
            }
            Node::Element(e) => {
                write_element(out, e);
                let block = known_block(&e.name) && !known_inline(&e.name);
                let next_is_element = matches!(nodes.get(at + 1), Some(Node::Element(_)));
                if block && next_is_element && parent.is_some_and(|p| !p.starts_with('p')) {
                    out.push('\n');
                }
            }
            Node::Comment => {}
        }
    }
}

fn write_element(out: &mut String, e: &Element) {
    out.push('<');
    out.push_str(&e.name);
    for (k, v) in &e.attrs {
        write_attr(out, &e.name, k, v);
    }
    out.push('>');
    if VOID.contains(&e.name.as_str()) || (e.name == "li" && e.children.is_empty()) {
        return;
    }
    let formats = known_block(&e.name) && !e.name.starts_with('p') && e.children.len() > 1;
    if formats && matches!(e.children.first(), Some(Node::Element(_))) {
        out.push('\n');
    }
    write_nodes(out, &e.children, Some(&e.name));
    if formats && matches!(e.children.last(), Some(Node::Element(_))) {
        out.push('\n');
    }
    out.push_str("</");
    out.push_str(&e.name);
    out.push('>');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_parses_and_writes_back_as_libxml2_formats_it() {
        let cases = [
            (
                "<p>a &amp; b &copy; &bogus; &#x41;</p>",
                "<p>a &amp; b © &amp;bogus; A</p>",
            ),
            (
                "<ul>\n<li><strong>x</strong> y</li>\n<li>z <code>c</code></li>\n</ul>",
                "<ul>\n<li>\n<strong>x</strong> y</li>\n<li>z <code>c</code>\n</li>\n</ul>",
            ),
            (
                "<div dir=\"rtl\">\n<h2>H</h2>",
                "<div dir=\"rtl\">\n<h2>H</h2>\n</div>",
            ),
            ("<p>a</b>b<br />c</p>", "<p>ab<br>c</p>"),
            ("<pre>\nkeep\n</pre>", "<pre>keep\n</pre>"),
            (
                "<a href=\"https://e.test/a b?x=1&amp;y=é\" title='say \"hi\"'>x</a>",
                "<a href=\"https://e.test/a%20b?x=1&amp;y=%C3%A9\" title='say \"hi\"'>x</a>",
            ),
            (
                "<h2><a href=\"/x\">v</a> (d)</h2>",
                "<h2>\n<a href=\"/x\">v</a> (d)</h2>",
            ),
            (
                "<h1>a</h1><h2>b</h2><div><p></p><p></p></div>",
                "<h1>a</h1><h2>b</h2><div>\n<p></p>\n<p></p>\n</div>",
            ),
            (
                "<ul><li><select>a</li><li>b</select></li></ul>",
                "<ul><li><select>ab</select></li></ul>",
            ),
        ];
        for (html, written) in cases {
            assert_eq!(serialize(&parse(html)), written, "{html}");
        }
    }
}
