use super::dom::{Element, Node};

const USER_CONTENT: &str = "user-content-";
const ELEMENTS: [&str; 61] = [
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "h7",
    "h8",
    "br",
    "b",
    "i",
    "strong",
    "em",
    "a",
    "pre",
    "code",
    "img",
    "tt",
    "div",
    "ins",
    "del",
    "sup",
    "sub",
    "p",
    "ol",
    "ul",
    "table",
    "thead",
    "tbody",
    "tfoot",
    "blockquote",
    "dl",
    "dt",
    "dd",
    "kbd",
    "q",
    "samp",
    "var",
    "hr",
    "ruby",
    "rt",
    "rp",
    "li",
    "tr",
    "td",
    "th",
    "s",
    "strike",
    "summary",
    "details",
    "caption",
    "figure",
    "figcaption",
    "abbr",
    "bdo",
    "cite",
    "dfn",
    "mark",
    "span",
    "time",
    "wbr",
];
const ANY_ELEMENT_ATTRS: [&str; 75] = [
    "abbr",
    "accept",
    "accept-charset",
    "accesskey",
    "action",
    "align",
    "alt",
    "aria-describedby",
    "aria-hidden",
    "aria-label",
    "aria-labelledby",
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
    "ismap",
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
    "rel",
    "rev",
    "role",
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
    "target",
    "title",
    "type",
    "usemap",
    "valign",
    "value",
    "vspace",
    "width",
    "itemprop",
    "itemscope",
    "itemtype",
];
const LINK_SCHEMES: [&str; 6] = [
    "http",
    "https",
    "mailto",
    "github-windows",
    "github-mac",
    "x-github-client",
];
const MEDIA_SCHEMES: [&str; 2] = ["http", "https"];

fn element_attr(element: &str, attr: &str) -> bool {
    match attr {
        "href" => element == "a",
        "src" | "longdesc" => element == "img",
        "cite" => matches!(element, "blockquote" | "del" | "ins" | "q"),
        "itemscope" | "itemtype" => element == "div",
        "id" => true,
        _ => ANY_ELEMENT_ATTRS.contains(&attr),
    }
}

pub(super) fn scheme(url: &str) -> Option<String> {
    let url = url.trim_start_matches(|c: char| c.is_ascii_whitespace() || c.is_ascii_control());
    let at = url.find([':', '/', '?', '#'])?;
    (url.as_bytes()[at] == b':').then(|| {
        url[..at]
            .chars()
            .filter(|c| !c.is_ascii_whitespace() && !c.is_ascii_control())
            .collect::<String>()
            .to_ascii_lowercase()
    })
}

fn allowed_url(attr: &str, url: &str) -> bool {
    let allowed: &[&str] = match attr {
        "href" => &LINK_SCHEMES,
        "src" | "longdesc" | "cite" => &MEDIA_SCHEMES,
        _ => return true,
    };
    scheme(url).is_none_or(|s| allowed.contains(&s.as_str()))
}

/// Removes what GitHub's sanitizer removes: elements outside its list keep their content, a
/// `script` loses it too, and attributes outside its list or with a link scheme it refuses go. An
/// `id` or `name` that stays starts with `user-content-`, and an `a` left without `href`, `name`
/// or `id` gives way to its content.
pub(super) fn clean(nodes: &mut Vec<Node>) {
    let mut out = Vec::with_capacity(nodes.len());
    for node in std::mem::take(nodes) {
        match node {
            node @ (Node::Text(_) | Node::Comment) => out.push(node),
            Node::Element(mut e) => {
                if e.name == "script" {
                    continue;
                }
                clean(&mut e.children);
                if ELEMENTS.contains(&e.name.as_str()) {
                    let name = e.name.clone();
                    e.attrs
                        .retain(|(k, v)| element_attr(&name, k) && allowed_url(k, v));
                    for (k, v) in &mut e.attrs {
                        if matches!(k.as_str(), "id" | "name") && !v.starts_with(USER_CONTENT) {
                            v.insert_str(0, USER_CONTENT);
                        }
                    }
                    let bare_link = e.name == "a"
                        && !e
                            .attrs
                            .iter()
                            .any(|(k, _)| matches!(k.as_str(), "href" | "name" | "id"));
                    if bare_link {
                        out.extend(e.children);
                    } else {
                        out.push(Node::Element(e));
                    }
                } else {
                    out.extend(e.children);
                }
            }
        }
    }
    merge_text(&mut out);
    *nodes = out;
}

pub(super) fn merge_text(nodes: &mut Vec<Node>) {
    let mut out: Vec<Node> = Vec::with_capacity(nodes.len());
    for node in std::mem::take(nodes) {
        match (out.last_mut(), node) {
            (Some(Node::Text(last)), Node::Text(t)) => last.push_str(&t),
            (_, node) => out.push(node),
        }
    }
    *nodes = out;
}

pub(super) fn element(name: &str, attrs: &[(&str, &str)], children: Vec<Node>) -> Node {
    Node::Element(Element::new(name, attrs, children))
}
