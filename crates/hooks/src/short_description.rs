use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};

const VISIBLE_CHARS: usize = 200;
const ELLIPSIS_ROOM: usize = 3;
const SAFE_SCHEMES: [&str; 3] = ["http", "https", "mailto"];
const VOID_ELEMENTS: [&str; 4] = ["br", "hr", "img", "input"];
const BLOCK_ELEMENTS: [&str; 18] = [
    "p",
    "li",
    "ul",
    "ol",
    "blockquote",
    "pre",
    "table",
    "thead",
    "tbody",
    "tr",
    "th",
    "td",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
];
const TABLE_TAGS_ON_THEIR_OWN_LINE: [&str; 9] = [
    "<table>", "<thead>", "<tbody>", "<tr>", "</th>", "</td>", "</tr>", "</thead>", "</tbody>",
];

fn safe_url(url: &str) -> bool {
    match url.find(':') {
        Some(at) if !url[..at].contains(['/', '?', '#']) => SAFE_SCHEMES
            .iter()
            .any(|scheme| url[..at].eq_ignore_ascii_case(scheme)),
        _ => true,
    }
}

fn newline_after(html: &str, tag: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find(tag) {
        let end = at + tag.len();
        out.push_str(&rest[..end]);
        rest = &rest[end..];
        if !rest.starts_with('\n') {
            out.push('\n');
        }
    }
    out.push_str(rest);
    out
}

fn rendered(body: &str) -> String {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let (mut unsafe_link, mut unsafe_image, mut in_script) = (false, false, false);
    let events = Parser::new_ext(body, options).filter_map(|event| match event {
        Event::InlineHtml(ref tag) => {
            let tag = tag.to_ascii_lowercase();
            if tag.starts_with("<script") || tag.starts_with("<style") {
                in_script = true;
            } else if tag.starts_with("</script") || tag.starts_with("</style") {
                in_script = false;
            }
            None
        }
        Event::Text(_) | Event::Code(_) if in_script => None,
        Event::Html(_) => None,
        Event::SoftBreak => Some(Event::HardBreak),
        Event::Start(Tag::Link { ref dest_url, .. }) if !safe_url(dest_url) => {
            unsafe_link = true;
            None
        }
        Event::End(TagEnd::Link) if unsafe_link => {
            unsafe_link = false;
            None
        }
        Event::Start(Tag::Image { ref dest_url, .. }) if !safe_url(dest_url) => {
            unsafe_image = true;
            None
        }
        Event::End(TagEnd::Image) if unsafe_image => {
            unsafe_image = false;
            None
        }
        event => Some(event),
    });
    let mut out = String::new();
    html::push_html(&mut out, events);
    let mut out = out
        .replace("<br />", "<br>")
        .replace(" style=\"text-align: ", " align=\"");
    for tag in TABLE_TAGS_ON_THEIR_OWN_LINE {
        out = newline_after(&out, tag);
    }
    out.truncate(out.trim_end_matches('\n').len());
    out
}

fn text_units(text: &str) -> Vec<&str> {
    let mut units = Vec::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let len = if c == '&' {
            rest.find(';').map_or(1, |at| at + 1)
        } else {
            c.len_utf8()
        };
        units.push(&rest[..len]);
        rest = &rest[len..];
    }
    units
}

fn element_name(tag: &str) -> &str {
    tag.trim_start_matches(['<', '/'])
        .split(|c: char| c.is_whitespace() || c == '>' || c == '/')
        .next()
        .unwrap_or_default()
}

struct Open<'a> {
    name: &'a str,
    starts_at: usize,
    has_text: bool,
}

/// GitHub's `short_description_html` of a release body and whether it was cut: the body
/// rendered as GitHub Flavored Markdown with raw HTML and unsafe link schemes removed, kept
/// whole while its text, the line breaks between elements included, is at most 200
/// characters; past that, the text that does not fit is cut three characters short and ends
/// with `…`, or is dropped with the elements it would have filled when fewer than four
/// characters are left, and the open elements are closed.
pub(crate) fn short_description_html(body: &str) -> (String, bool) {
    let html = rendered(body);
    let mut out = String::with_capacity(html.len());
    let mut open: Vec<Open<'_>> = Vec::new();
    let mut left = VISIBLE_CHARS;
    let mut rest = html.as_str();
    while !rest.is_empty() {
        if rest.starts_with('<') {
            let end = rest.find('>').map_or(rest.len(), |at| at + 1);
            let tag = &rest[..end];
            rest = &rest[end..];
            let name = element_name(tag);
            if tag.starts_with("</") {
                open.pop();
            } else if !tag.ends_with("/>") && !VOID_ELEMENTS.contains(&name) {
                open.push(Open {
                    name,
                    starts_at: out.len(),
                    has_text: false,
                });
            }
            out.push_str(tag);
            continue;
        }
        let end = rest.find('<').unwrap_or(rest.len());
        let units = text_units(&rest[..end]);
        if units.len() <= left {
            left -= units.len();
            out.push_str(&rest[..end]);
            for o in &mut open {
                o.has_text = true;
            }
            rest = &rest[end..];
            continue;
        }
        if left > ELLIPSIS_ROOM {
            out.extend(units[..left - ELLIPSIS_ROOM].iter().copied());
            out.push('…');
            for o in &mut open {
                o.has_text = true;
            }
        }
        while open.last().is_some_and(|o| !o.has_text) {
            if let Some(empty) = open.pop() {
                out.truncate(empty.starts_at);
            }
        }
        for (i, o) in open.iter().rev().enumerate() {
            if i > 0 && BLOCK_ELEMENTS.contains(&open[open.len() - i].name) {
                out.push('\n');
            }
            out.push_str("</");
            out.push_str(o.name);
            out.push('>');
        }
        return (out, true);
    }
    (out, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_of_up_to_200_visible_characters_renders_whole() {
        let cases = [
            ("", ""),
            (
                "Fixes **one** bug.",
                "<p>Fixes <strong>one</strong> bug.</p>",
            ),
            ("one\ntwo", "<p>one<br>\ntwo</p>"),
            (
                "## Changes\n\n- one\n- two",
                "<h2>Changes</h2>\n<ul>\n<li>one</li>\n<li>two</li>\n</ul>",
            ),
            (
                "| A | B |\n|---|---|\n| 1 | 2 |",
                "<table>\n<thead>\n<tr>\n<th>A</th>\n<th>B</th>\n</tr>\n</thead>\n<tbody>\n<tr>\n<td>1</td>\n<td>2</td>\n</tr>\n</tbody>\n</table>",
            ),
        ];
        for (body, html) in cases {
            assert_eq!(
                short_description_html(body),
                (html.to_owned(), false),
                "{body}"
            );
        }
    }

    #[test]
    fn raw_html_and_unsafe_links_are_removed() {
        let (html, _) = short_description_html(
            "Hi <script>alert(1)</script> [x](javascript:alert(1)) [y](https://e.test) ![i](data:x)",
        );
        assert_eq!(html, "<p>Hi  x <a href=\"https://e.test\">y</a> i</p>");
    }

    #[test]
    fn longer_text_is_cut_three_characters_short_and_ends_with_an_ellipsis() {
        // Given text past 200 characters: one paragraph, two lines, and a list whose line
        // breaks between elements count
        let long_line = "a".repeat(250);
        let two_lines = format!("{}\n{}", "b".repeat(100), "c".repeat(150));
        let list = format!("- {}\n- {}", "d".repeat(100), "e".repeat(150));
        // When each becomes a short description
        // Then the text stops at 197 characters with an ellipsis and every element is closed
        assert_eq!(
            short_description_html(&long_line),
            (format!("<p>{}…</p>", "a".repeat(197)), true)
        );
        assert_eq!(
            short_description_html(&two_lines),
            (
                format!("<p>{}<br>\n{}…</p>", "b".repeat(100), "c".repeat(96)),
                true
            )
        );
        assert_eq!(
            short_description_html(&list),
            (
                format!(
                    "<ul>\n<li>{}</li>\n<li>{}…</li>\n</ul>",
                    "d".repeat(100),
                    "e".repeat(95)
                ),
                true
            )
        );
    }

    #[test]
    fn text_that_starts_after_the_last_characters_is_dropped_with_its_empty_elements() {
        // Given a table whose third row starts exactly when the 200 characters run out
        let body = format!(
            "## H\n\n| A | B |\n|---|---|\n| x | {} |\n| z | w |",
            "y".repeat(182)
        );
        // When it becomes a short description
        let (html, truncated) = short_description_html(&body);
        // Then the row stays without cells, no ellipsis is added, and every element is closed
        assert!(truncated);
        assert_eq!(
            html,
            format!(
                "<h2>H</h2>\n<table>\n<thead>\n<tr>\n<th>A</th>\n<th>B</th>\n</tr>\n</thead>\n<tbody>\n<tr>\n<td>x</td>\n<td>{}</td>\n</tr>\n<tr>\n</tr>\n</tbody>\n</table>",
                "y".repeat(182)
            )
        );
    }
}
