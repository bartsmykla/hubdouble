use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::LazyLock;

use fancy_regex::Regex;

use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, CowStr, Event, LinkType, Options, Parser, Tag, TagEnd,
};

use unicase::UniCase;

use super::html::{self, Frame, Raw};
use super::{Settings, inline};

const SCOPES: [(&str, &str); 50] = [
    ("bash", "source-shell"),
    ("c", "source-c"),
    ("c++", "source-c++"),
    ("console", "text-shell-session"),
    ("cpp", "source-c++"),
    ("cs", "source-cs"),
    ("csharp", "source-cs"),
    ("css", "source-css"),
    ("diff", "source-diff"),
    ("dockerfile", "source-dockerfile"),
    ("go", "source-go"),
    ("golang", "source-go"),
    ("graphql", "source-graphql"),
    ("hcl", "source-hcl"),
    ("html", "text-html-basic"),
    ("ini", "source-ini"),
    ("java", "source-java"),
    ("javascript", "source-js"),
    ("js", "source-js"),
    ("json", "source-json"),
    ("kotlin", "source-kotlin"),
    ("lua", "source-lua"),
    ("makefile", "source-makefile"),
    ("markdown", "text-md"),
    ("md", "text-md"),
    ("perl", "source-perl"),
    ("php", "text-html-php"),
    ("powershell", "source-powershell"),
    ("py", "source-python"),
    ("python", "source-python"),
    ("rb", "source-ruby"),
    ("rs", "source-rust"),
    ("ruby", "source-ruby"),
    ("rust", "source-rust"),
    ("scala", "source-scala"),
    ("sh", "source-shell"),
    ("shell", "source-shell"),
    ("sql", "source-sql"),
    ("swift", "source-swift"),
    ("terraform", "source-hcl"),
    ("toml", "source-toml"),
    ("ts", "source-ts"),
    ("typescript", "source-ts"),
    ("xml", "text-xml"),
    ("yaml", "source-yaml"),
    ("yml", "source-yaml"),
    ("zsh", "source-shell"),
    ("jsonc", "source-json-comments"),
    ("tsx", "source-tsx"),
    ("jsx", "source-js-jsx"),
];

const MAX_TABLE_CELLS: usize = 200_000;
const LINK_ICON: &str = "<svg data-component=\"Octicon\" class=\"octicon octicon-link\" viewBox=\"0 0 16 16\" version=\"1.1\" width=\"16\" height=\"16\" aria-hidden=\"true\"><path d=\"m7.775 3.275 1.25-1.25a3.5 3.5 0 1 1 4.95 4.95l-2.5 2.5a3.5 3.5 0 0 1-4.95 0 .751.751 0 0 1 .018-1.042.751.751 0 0 1 1.042-.018 1.998 1.998 0 0 0 2.83 0l2.5-2.5a2.002 2.002 0 0 0-2.83-2.83l-1.25 1.25a.751.751 0 0 1-1.042-.018.751.751 0 0 1-.018-1.042Zm-4.69 9.64a1.998 1.998 0 0 0 2.83 0l1.25-1.25a.751.751 0 0 1 1.042.018.751.751 0 0 1 .018 1.042l-1.25 1.25a3.5 3.5 0 1 1-4.95-4.95l2.5-2.5a3.5 3.5 0 0 1 4.95 0 .751.751 0 0 1-.018 1.042.751.751 0 0 1-1.042.018 1.998 1.998 0 0 0-2.83 0l-2.5 2.5a1.998 1.998 0 0 0 0 2.83Z\"></path></svg>";

/// What GitHub drops from the text of a heading for its anchor: all but Ruby's word characters
/// (letters, marks, decimal digits, connectors and the two join controls U+200C and U+200D),
/// `-` and the space.
static OUTSIDE_A_SLUG: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"[^\p{Alphabetic}\p{M}\p{Nd}\p{Pc}\x{200C}\x{200D}\- ]").ok());

const ALERTS: [(&str, &str, &str, &str); 5] = [
    (
        "note",
        "Note",
        "info",
        "M0 8a8 8 0 1 1 16 0A8 8 0 0 1 0 8Zm8-6.5a6.5 6.5 0 1 0 0 13 6.5 6.5 0 0 0 0-13ZM6.5 7.75A.75.75 0 0 1 7.25 7h1a.75.75 0 0 1 .75.75v2.75h.25a.75.75 0 0 1 0 1.5h-2a.75.75 0 0 1 0-1.5h.25v-2h-.25a.75.75 0 0 1-.75-.75ZM8 6a1 1 0 1 1 0-2 1 1 0 0 1 0 2Z",
    ),
    (
        "tip",
        "Tip",
        "light-bulb",
        "M8 1.5c-2.363 0-4 1.69-4 3.75 0 .984.424 1.625.984 2.304l.214.253c.223.264.47.556.673.848.284.411.537.896.621 1.49a.75.75 0 0 1-1.484.211c-.04-.282-.163-.547-.37-.847a8.456 8.456 0 0 0-.542-.68c-.084-.1-.173-.205-.268-.32C3.201 7.75 2.5 6.766 2.5 5.25 2.5 2.31 4.863 0 8 0s5.5 2.31 5.5 5.25c0 1.516-.701 2.5-1.328 3.259-.095.115-.184.22-.268.319-.207.245-.383.453-.541.681-.208.3-.33.565-.37.847a.751.751 0 0 1-1.485-.212c.084-.593.337-1.078.621-1.489.203-.292.45-.584.673-.848.075-.088.147-.173.213-.253.561-.679.985-1.32.985-2.304 0-2.06-1.637-3.75-4-3.75ZM5.75 12h4.5a.75.75 0 0 1 0 1.5h-4.5a.75.75 0 0 1 0-1.5ZM6 15.25a.75.75 0 0 1 .75-.75h2.5a.75.75 0 0 1 0 1.5h-2.5a.75.75 0 0 1-.75-.75Z",
    ),
    (
        "important",
        "Important",
        "report",
        "M0 1.75C0 .784.784 0 1.75 0h12.5C15.216 0 16 .784 16 1.75v9.5A1.75 1.75 0 0 1 14.25 13H8.06l-2.573 2.573A1.458 1.458 0 0 1 3 14.543V13H1.75A1.75 1.75 0 0 1 0 11.25Zm1.75-.25a.25.25 0 0 0-.25.25v9.5c0 .138.112.25.25.25h2a.75.75 0 0 1 .75.75v2.19l2.72-2.72a.749.749 0 0 1 .53-.22h6.5a.25.25 0 0 0 .25-.25v-9.5a.25.25 0 0 0-.25-.25Zm7 2.25v2.5a.75.75 0 0 1-1.5 0v-2.5a.75.75 0 0 1 1.5 0ZM9 9a1 1 0 1 1-2 0 1 1 0 0 1 2 0Z",
    ),
    (
        "warning",
        "Warning",
        "alert",
        "M6.457 1.047c.659-1.234 2.427-1.234 3.086 0l6.082 11.378A1.75 1.75 0 0 1 14.082 15H1.918a1.75 1.75 0 0 1-1.543-2.575Zm1.763.707a.25.25 0 0 0-.44 0L1.698 13.132a.25.25 0 0 0 .22.368h12.164a.25.25 0 0 0 .22-.368Zm.53 3.996v2.5a.75.75 0 0 1-1.5 0v-2.5a.75.75 0 0 1 1.5 0ZM9 11a1 1 0 1 1-2 0 1 1 0 0 1 2 0Z",
    ),
    (
        "caution",
        "Caution",
        "stop",
        "M4.47.22A.749.749 0 0 1 5 0h6c.199 0 .389.079.53.22l4.25 4.25c.141.14.22.331.22.53v6a.749.749 0 0 1-.22.53l-4.25 4.25A.749.749 0 0 1 11 16H5a.749.749 0 0 1-.53-.22L.22 11.53A.749.749 0 0 1 0 11V5c0-.199.079-.389.22-.53Zm.84 1.28L1.5 5.31v5.38l3.81 3.81h5.38l3.81-3.81V5.31L10.69 1.5ZM8 4a.75.75 0 0 1 .75.75v3.5a.75.75 0 0 1-1.5 0v-3.5A.75.75 0 0 1 8 4Zm0 8a1 1 0 1 1 0-2 1 1 0 0 1 0 2Z",
    ),
];

/// The inline children of an element that libxml2 writes on lines of their own.
struct Children {
    start: usize,
    count: usize,
    first_element: bool,
    last_element: bool,
    last_text: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Part {
    Outside,
    Head,
    Body,
}

struct Heading {
    level: usize,
    start: usize,
    label: String,
    slug: String,
}

struct Picture {
    target: String,
    title: String,
    alt: String,
}

struct Cited {
    label: String,
    count: usize,
}

/// Text that the finished document gets at a place of the output as it stands now.
struct Addition {
    at: usize,
    text: &'static str,
}

struct List {
    attributes: usize,
    tasks: bool,
}

struct Writer<'s, 'a> {
    settings: &'s Settings<'s>,
    out: String,
    raw: Raw,
    links: Vec<bool>,
    spans: usize,
    children: Vec<Children>,
    heading: Option<Heading>,
    picture: Option<Picture>,
    slugs: HashSet<String>,
    slug_counts: HashMap<String, usize>,
    aligns: Vec<Alignment>,
    cell: usize,
    part: Part,
    code: Option<bool>,
    lists: Vec<List>,
    additions: Vec<Addition>,
    plain_alerts: Vec<bool>,
    join_next: bool,
    framed: bool,
    marks: Vec<usize>,
    notes: HashMap<String, Vec<Event<'a>>>,
    note_labels: HashMap<String, String>,
    cited: Vec<Cited>,
    cited_places: HashMap<String, usize>,
    run: String,
}

/// The events of a parser with each run of text events as one, and a task marker without a
/// text after it as the text that GitHub leaves it.
struct Merged<'a, I: Iterator<Item = Event<'a>>> {
    events: I,
    held: Option<Event<'a>>,
}

impl<'a, I: Iterator<Item = Event<'a>>> Merged<'a, I> {
    /// `first` and the events of its kind that follow it, as one: text, or with `html` the
    /// lines of an HTML block, which the parser gives one by one.
    fn run(&mut self, first: CowStr<'a>, html: bool) -> CowStr<'a> {
        let mut run: Option<String> = None;
        loop {
            let more = match self.events.next() {
                Some(Event::Text(more)) if !html => more,
                Some(Event::Html(more)) if html => more,
                other => {
                    self.held = other;
                    break;
                }
            };
            let run = run.get_or_insert_with(|| {
                let mut run = String::with_capacity(2 * (first.len() + more.len()));
                run.push_str(&first);
                run
            });
            run.push_str(&more);
        }
        run.map_or(first, Into::into)
    }
}

impl<'a, I: Iterator<Item = Event<'a>>> Iterator for Merged<'a, I> {
    type Item = Event<'a>;

    fn next(&mut self) -> Option<Event<'a>> {
        match self.held.take().or_else(|| self.events.next())? {
            Event::Text(first) => Some(Event::Text(self.run(first, false))),
            Event::Html(first) => Some(Event::Html(self.run(first, true))),
            Event::TaskListMarker(done) => {
                self.held = self.events.next();
                if matches!(
                    self.held,
                    Some(Event::End(TagEnd::Item | TagEnd::Paragraph))
                ) {
                    Some(Event::Text(if done { "[x]" } else { "[ ]" }.into()))
                } else {
                    Some(Event::TaskListMarker(done))
                }
            }
            event => Some(event),
        }
    }
}

/// Events with the two after the current one in view.
struct Ahead<'a, I: Iterator<Item = Event<'a>>> {
    events: I,
    next: VecDeque<Event<'a>>,
}

impl<'a, I: Iterator<Item = Event<'a>>> Ahead<'a, I> {
    fn take(&mut self) -> Option<Event<'a>> {
        let event = self.next.pop_front().or_else(|| self.events.next())?;
        while self.next.len() < 2 {
            match self.events.next() {
                Some(event) => self.next.push_back(event),
                None => break,
            }
        }
        Some(event)
    }

    fn starts_with_task(&self) -> bool {
        matches!(
            (self.next.front(), self.next.get(1)),
            (Some(Event::TaskListMarker(_)), _)
                | (
                    Some(Event::Start(Tag::Paragraph)),
                    Some(Event::TaskListMarker(_))
                )
        )
    }
}

impl<'a> Writer<'_, 'a> {
    fn line(&mut self) {
        if self.join_next {
            self.join_next = false;
        } else if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
    }

    fn directed(&self) -> &'static str {
        if self.settings.context {
            " dir=\"auto\""
        } else {
            ""
        }
    }

    fn translated(&self) -> &'static str {
        if self.settings.gfm {
            " class=\"notranslate\""
        } else {
            ""
        }
    }

    fn linked(&self) -> bool {
        !self.links.is_empty() || self.raw.in_anchor()
    }

    fn child(&mut self, element: bool) {
        if self.spans > 0 {
            return;
        }
        if let Some(children) = self.children.last_mut() {
            if !element && children.last_text {
                return;
            }
            if children.count == 0 {
                children.first_element = element;
            }
            children.count += 1;
            children.last_element = element;
            children.last_text = !element;
        }
    }

    fn open_children(&mut self) {
        if !self.settings.gfm && !self.settings.page {
            self.children.push(Children {
                start: self.out.len(),
                count: 0,
                first_element: false,
                last_element: false,
                last_text: false,
            });
        }
    }

    fn close_children(&mut self, block_follows: bool, in_place: bool) {
        if self.settings.gfm || self.settings.page {
            return;
        }
        let Some(children) = self.children.pop() else {
            return;
        };
        if children.count < 2 {
            return;
        }
        if children.last_element && !block_follows && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
        if children.first_element && !self.out[children.start..].starts_with('\n') {
            if in_place {
                self.out.insert(children.start, '\n');
            } else {
                self.additions.push(Addition {
                    at: children.start,
                    text: "\n",
                });
            }
        }
    }

    fn block_in_item(&mut self) {
        if self.spans == 0
            && let Some(children) = self.children.last_mut()
        {
            if children.count == 0 {
                children.first_element = false;
            }
            children.count += 1;
            children.last_element = false;
            children.last_text = false;
        }
    }

    fn slug(&mut self, text: &str) -> String {
        let lower = text.to_lowercase();
        let kept = match &*OUTSIDE_A_SLUG {
            Some(outside) => outside.replace_all(&lower, ""),
            None => lower
                .chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
                .collect::<String>()
                .into(),
        };
        let slug = kept.replace(' ', "-");
        let mut unique = slug.clone();
        while self.slugs.contains(&unique) {
            let count = self.slug_counts.entry(slug.clone()).or_insert(0);
            *count += 1;
            unique = format!("{slug}-{count}");
        }
        self.slugs.insert(unique.clone());
        unique
    }

    fn end_heading(&mut self) {
        let Some(heading) = self.heading.take() else {
            return;
        };
        let level = heading.level;
        if self.settings.gfm {
            let _ = writeln!(self.out, "</h{level}>");
            return;
        }
        self.close_children(false, true);
        let content = self.out.split_off(heading.start);
        if content.is_empty() {
            let _ = writeln!(self.out, "<h{level}></h{level}>");
            return;
        }
        let slug = self.slug(&heading.slug);
        let prefix = if slug.is_empty() { "" } else { "user-content-" };
        let (directed, icon) = if self.settings.page {
            (" dir=\"auto\"", LINK_ICON)
        } else {
            (
                "",
                "<span aria-hidden=\"true\" class=\"octicon octicon-link\"></span>",
            )
        };
        let _ = write!(
            self.out,
            "<div class=\"markdown-heading\"{directed}>\
             <h{level} class=\"heading-element\"{directed}>{content}</h{level}>\
             <a id=\"{prefix}{slug}\" class=\"anchor\" aria-label=\"Permalink: "
        );
        html::attribute(&mut self.out, &heading.label);
        let _ = writeln!(self.out, "\" href=\"#{slug}\">{icon}</a></div>");
    }

    fn text(&mut self, text: &str) {
        if let Some(picture) = &mut self.picture {
            picture.alt.push_str(text);
            return;
        }
        if self.code.is_some() {
            html::text(&mut self.out, text);
            return;
        }
        if let Some(heading) = &mut self.heading {
            heading.slug.push_str(text);
            if !text.trim().is_empty() {
                heading.label.push_str(text);
            }
        }
        if self.raw.in_code() {
            html::text(&mut self.out, text);
            return;
        }
        self.child(false);
        let linked = self.linked();
        inline::text(&mut self.out, text, self.settings, linked);
    }

    fn start_code(&mut self, kind: &CodeBlockKind<'_>) {
        self.line();
        let info = match kind {
            CodeBlockKind::Fenced(info) => info.trim(),
            CodeBlockKind::Indented => "",
        };
        let language = info.split([' ', '\t', ',']).next().unwrap_or("");
        let translated = self.translated();
        let lower = language.to_ascii_lowercase();
        if let Some((_, scope)) = SCOPES.iter().find(|(name, _)| *name == lower) {
            let directed = self.directed();
            let _ = write!(
                self.out,
                "<div class=\"highlight highlight-{scope}\"{directed}><pre{translated}>"
            );
            self.code = Some(true);
            return;
        }
        self.out.push_str("<pre");
        if !language.is_empty() {
            self.out.push_str(" lang=\"");
            html::attribute(&mut self.out, language);
            self.out.push('"');
        }
        let _ = write!(self.out, "{translated}><code{translated}>");
        self.code = Some(false);
    }

    fn end_code(&mut self) {
        if self.code.take() == Some(true) {
            let kept = self.out.trim_end_matches('\n').len();
            self.out.truncate(kept);
            self.out.push_str("</pre></div>\n");
        } else {
            self.out.push_str("</code></pre>\n");
        }
    }

    fn start_link(&mut self, kind: LinkType, target: &str, title: &str) {
        let target = if kind == LinkType::Email && !target.contains(':') {
            format!("mailto:{target}")
        } else {
            target.to_owned()
        };
        let kept = html::allowed_url(&target);
        self.links.push(kept);
        if !kept {
            return;
        }
        self.child(true);
        self.spans += 1;
        self.out.push_str("<a href=\"");
        html::href(&mut self.out, &target);
        self.out.push('"');
        if !title.is_empty() {
            self.out.push_str(" title=\"");
            html::attribute(&mut self.out, title);
            self.out.push('"');
        }
        if html::foreign(&target, self.settings) {
            self.out.push_str(" rel=\"nofollow\"");
        }
        self.out.push('>');
    }

    fn end_picture(&mut self) {
        let Some(picture) = self.picture.take() else {
            return;
        };
        self.child(true);
        let mut attributes = String::from(" alt=\"");
        html::attribute(&mut attributes, &picture.alt);
        attributes.push('"');
        if !picture.title.is_empty() {
            attributes.push_str(" title=\"");
            html::attribute(&mut attributes, &picture.title);
            attributes.push('"');
        }
        let linked = self.linked();
        html::image(
            &mut self.out,
            self.settings,
            Some(&picture.target),
            ("", &attributes),
            None,
            if linked { Frame::Linked } else { Frame::Own },
        );
    }

    fn note_name(&self, label: &str, reference: bool, again: usize) -> String {
        let mut name = String::from(if reference { "fnref-" } else { "fn-" });
        let written = self.note_labels.get(label).map_or(label, String::as_str);
        let escaped = utf8_percent_encode(written, NOTE_NAME).to_string();
        html::attribute(&mut name, &escaped);
        if again > 1 {
            let _ = write!(name, "-{again}");
        }
        if self.settings.gfm {
            let _ = write!(name, "-{}", self.run);
        }
        name
    }

    fn cite(&mut self, label: &str) {
        self.child(true);
        let label = folded(label);
        let cited = &mut self.cited;
        let place = *self.cited_places.entry(label.clone()).or_insert_with(|| {
            cited.push(Cited { label, count: 0 });
            cited.len() - 1
        });
        self.cited[place].count += 1;
        let again = self.cited[place].count;
        let label = self.cited[place].label.clone();
        let target = self.note_name(&label, false, 1);
        let mut own = self.note_name(&label, true, again);
        let (prefix, described) = if self.settings.gfm {
            own.make_ascii_lowercase();
            ("user-content-", " aria-describedby=\"footnote-label\"")
        } else {
            ("", "")
        };
        let _ = write!(
            self.out,
            "<sup><a href=\"#{prefix}{target}\" id=\"user-content-{own}\" \
             data-footnote-ref=\"\"{described}>{}</a></sup>",
            place + 1
        );
    }

    fn back_links(&mut self, place: usize) {
        let count = self.cited[place].count;
        let (prefix, class) = if self.settings.gfm {
            ("user-content-", " class=\"data-footnote-backref\"")
        } else {
            ("", "")
        };
        let number = place + 1;
        for again in 1..=count {
            let target = self.note_name(&self.cited[place].label, true, again);
            if again > 1 {
                let _ = write!(
                    self.out,
                    " <a href=\"#{prefix}{target}\" data-footnote-backref=\"\" \
                     aria-label=\"Back to reference {number}-{again}\"{class}>↩<sup>{again}</sup></a>"
                );
            } else {
                let _ = write!(
                    self.out,
                    "<a href=\"#{prefix}{target}\" data-footnote-backref=\"\" \
                     aria-label=\"Back to reference {number}\"{class}>↩</a>"
                );
            }
        }
    }

    fn write_notes(&mut self) {
        let mut place = 0;
        while let Some(cited) = self.cited.get(place) {
            let events = self.notes.remove(&cited.label).unwrap_or_default();
            let own = self.note_name(&cited.label, false, 1);
            if place == 0 {
                self.line();
                let directed = self.directed();
                if self.settings.gfm {
                    let _ = writeln!(
                        self.out,
                        "<section data-footnotes=\"\" class=\"footnotes\">\
                         <h2 id=\"footnote-label\" class=\"sr-only\"{directed}>Footnotes</h2>\n\
                         <ol{directed}>"
                    );
                } else {
                    self.out.push_str("<section data-footnotes=\"\">\n<ol>\n");
                }
            }
            let _ = writeln!(self.out, "<li id=\"user-content-{own}\">");
            self.events(events.into_iter());
            if self.out.ends_with("</p>\n") {
                self.out.truncate(self.out.len() - "</p>\n".len());
                self.out.push(' ');
                self.back_links(place);
                self.out.push_str("</p>\n");
            } else {
                self.line();
                self.back_links(place);
                self.out.push('\n');
            }
            self.out.push_str("</li>\n");
            place += 1;
        }
        if place > 0 {
            self.out.push_str("</ol>\n</section>\n");
        }
    }

    fn keep_note<I: Iterator<Item = Event<'a>>>(&mut self, label: &str, events: &mut Ahead<'a, I>) {
        let mut note = Vec::new();
        let mut depth = 0usize;
        while let Some(event) = events.take() {
            match &event {
                Event::Start(_) => depth += 1,
                Event::End(_) if depth == 0 => break,
                Event::End(_) => depth -= 1,
                _ => {}
            }
            note.push(event);
        }
        self.notes.entry(folded(label)).or_insert(note);
    }

    fn start_alert(&mut self, kind: BlockQuoteKind, empty: bool) {
        let name = match kind {
            BlockQuoteKind::Note => "note",
            BlockQuoteKind::Tip => "tip",
            BlockQuoteKind::Important => "important",
            BlockQuoteKind::Warning => "warning",
            BlockQuoteKind::Caution => "caution",
        };
        self.plain_alerts.push(empty);
        if empty {
            let directed = self.directed();
            let _ = writeln!(
                self.out,
                "<blockquote>\n<p{directed}>[!{}]</p>",
                name.to_ascii_uppercase()
            );
            return;
        }
        let Some((_, title, icon, path)) = ALERTS.iter().find(|(n, ..)| *n == name) else {
            return;
        };
        let directed = self.directed();
        let _ = write!(
            self.out,
            "<div class=\"markdown-alert markdown-alert-{name}\"{directed}>\
             <p class=\"markdown-alert-title\"{directed}>\
             <svg data-component=\"Octicon\" class=\"octicon octicon-{icon} mr-2\" \
             viewBox=\"0 0 16 16\" version=\"1.1\" width=\"16\" height=\"16\" \
             aria-hidden=\"true\"><path d=\"{path}\"></path></svg>{title}</p>"
        );
        self.join_next = true;
    }

    fn start(&mut self, tag: &Tag<'a>, next: [Option<&Event<'a>>; 2], task: bool) {
        match tag {
            Tag::Paragraph => {
                self.block_in_item();
                self.line();
                let directed = self.directed();
                let _ = write!(self.out, "<p{directed}>");
                self.marks.push(self.raw.mark());
            }
            Tag::Heading { level, .. } => {
                self.line();
                let level = *level as usize;
                if self.settings.gfm {
                    let directed = self.directed();
                    let _ = write!(self.out, "<h{level}{directed}>");
                }
                self.heading = Some(Heading {
                    level,
                    start: self.out.len(),
                    label: String::new(),
                    slug: String::new(),
                });
                self.open_children();
            }
            Tag::BlockQuote(kind) => {
                self.block_in_item();
                self.line();
                if let Some(kind) = kind {
                    let empty = matches!(next[0], Some(Event::End(TagEnd::BlockQuote(_))));
                    self.start_alert(*kind, empty);
                } else {
                    self.plain_alerts.push(true);
                    self.out.push_str("<blockquote>\n");
                }
            }
            Tag::CodeBlock(kind) => {
                self.block_in_item();
                self.start_code(kind);
            }
            Tag::HtmlBlock => {
                self.block_in_item();
                self.line();
                if let [
                    Some(Event::Html(source)),
                    Some(Event::End(TagEnd::HtmlBlock)),
                ] = next
                    && html::lone_image(source)
                {
                    let directed = self.directed();
                    let _ = write!(self.out, "<p{directed}>");
                    self.framed = true;
                }
            }
            Tag::List(first) => self.start_list(*first),
            Tag::Item => {
                self.line();
                if task {
                    if let Some(list) = self.lists.last_mut() {
                        list.tasks = true;
                    }
                    self.out.push_str("<li class=\"task-list-item\">");
                } else {
                    self.out.push_str("<li>");
                }
                self.open_children();
            }
            Tag::Table(_) | Tag::TableHead | Tag::TableRow | Tag::TableCell => {
                self.start_table(tag);
            }
            Tag::Emphasis => self.span("<em>"),
            Tag::Strong => self.span("<strong>"),
            Tag::Strikethrough => self.span("<del>"),
            Tag::Link {
                link_type,
                dest_url,
                title,
                ..
            } if self.picture.is_none() => self.start_link(*link_type, dest_url, title),
            Tag::Image {
                dest_url, title, ..
            } if self.picture.is_none() => {
                self.picture = Some(Picture {
                    target: dest_url.to_string(),
                    title: title.to_string(),
                    alt: String::new(),
                });
            }
            _ => {}
        }
    }

    fn start_list(&mut self, first: Option<u64>) {
        self.block_in_item();
        self.line();
        let name = if first.is_some() { "ol" } else { "ul" };
        let _ = write!(self.out, "<{name}");
        if let Some(first) = first.filter(|first| *first != 1) {
            let _ = write!(self.out, " start=\"{first}\"");
        }
        self.lists.push(List {
            attributes: self.out.len(),
            tasks: false,
        });
        self.out.push_str(">\n");
    }

    fn end_list(&mut self, ordered: bool) {
        if let Some(list) = self.lists.pop() {
            let text = if list.tasks {
                " class=\"contains-task-list\""
            } else {
                self.directed()
            };
            if !text.is_empty() {
                self.additions.push(Addition {
                    at: list.attributes,
                    text,
                });
            }
        }
        self.out
            .push_str(if ordered { "</ol>\n" } else { "</ul>\n" });
    }

    fn start_table(&mut self, tag: &Tag<'a>) {
        match tag {
            Tag::Table(aligns) => {
                self.block_in_item();
                self.line();
                self.aligns.clone_from(aligns);
                if self.settings.gfm {
                    self.out
                        .push_str("<markdown-accessiblity-table><table role=\"table\">\n");
                } else if self.settings.page {
                    self.out.push_str("<markdown-accessiblity-table><table>\n");
                } else {
                    self.out.push_str("<table>\n");
                }
            }
            Tag::TableHead => {
                self.part = Part::Head;
                self.cell = 0;
                self.out.push_str("<thead>\n<tr>\n");
            }
            Tag::TableRow => {
                self.cell = 0;
                if self.part != Part::Body {
                    self.part = Part::Body;
                    self.out.push_str("<tbody>\n");
                }
                self.out.push_str("<tr>\n");
            }
            _ => {
                let name = if self.part == Part::Head { "th" } else { "td" };
                let align = match self.aligns.get(self.cell) {
                    Some(Alignment::Left) => " align=\"left\"",
                    Some(Alignment::Center) => " align=\"center\"",
                    Some(Alignment::Right) => " align=\"right\"",
                    _ => "",
                };
                let _ = write!(self.out, "<{name}{align}>");
                self.open_children();
            }
        }
    }

    fn span(&mut self, open: &str) {
        if self.picture.is_some() {
            return;
        }
        self.child(true);
        self.spans += 1;
        self.out.push_str(open);
    }

    fn end_span(&mut self, close: &str) {
        if self.picture.is_some() {
            return;
        }
        self.spans = self.spans.saturating_sub(1);
        self.out.push_str(close);
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                if let Some(mark) = self.marks.pop() {
                    self.raw.close_to(&mut self.out, mark);
                }
                self.out.push_str("</p>\n");
            }
            TagEnd::Heading(_) => self.end_heading(),
            TagEnd::BlockQuote(_) => {
                self.line();
                match self.plain_alerts.pop() {
                    Some(false) => self.out.push_str("</div>\n"),
                    _ => self.out.push_str("</blockquote>\n"),
                }
            }
            TagEnd::CodeBlock => self.end_code(),
            TagEnd::HtmlBlock => {
                if std::mem::take(&mut self.framed) {
                    let kept = self.out.trim_end_matches('\n').len();
                    self.out.truncate(kept);
                    self.out.push_str("</p>");
                }
                self.line();
            }
            TagEnd::List(ordered) => self.end_list(ordered),
            TagEnd::Item => {
                let block_follows = self.out.ends_with('\n');
                self.close_children(block_follows, false);
                self.out.push_str("</li>\n");
            }
            TagEnd::Table => {
                if self.part == Part::Body {
                    self.out.push_str("</tbody>\n");
                }
                self.part = Part::Outside;
                self.out.push_str("</table>");
                if self.settings.gfm || self.settings.page {
                    self.out.push_str("</markdown-accessiblity-table>");
                }
                self.out.push('\n');
            }
            TagEnd::TableHead => {
                self.part = Part::Outside;
                self.out.push_str("</tr>\n</thead>\n");
            }
            TagEnd::TableRow => self.out.push_str("</tr>\n"),
            TagEnd::TableCell => {
                self.close_children(false, false);
                self.out.push_str(if self.part == Part::Head {
                    "</th>\n"
                } else {
                    "</td>\n"
                });
                self.cell += 1;
            }
            TagEnd::Emphasis => self.end_span("</em>"),
            TagEnd::Strong => self.end_span("</strong>"),
            TagEnd::Strikethrough => self.end_span("</del>"),
            TagEnd::Link if self.picture.is_none() && self.links.pop() == Some(true) => {
                self.end_span("</a>");
            }
            _ => {}
        }
    }

    fn events<I: Iterator<Item = Event<'a>>>(&mut self, events: I) {
        let mut events = Ahead {
            events,
            next: VecDeque::with_capacity(2),
        };
        let mut pictures = 0usize;
        while let Some(event) = events.take() {
            let next = [events.next.front(), events.next.get(1)];
            match &event {
                Event::Start(Tag::FootnoteDefinition(label)) => {
                    self.keep_note(label, &mut events);
                }
                Event::Start(tag @ Tag::Image { .. }) => {
                    pictures += 1;
                    self.start(tag, next, false);
                }
                Event::End(TagEnd::Image) => {
                    pictures = pictures.saturating_sub(1);
                    if pictures == 0 {
                        self.end_picture();
                    }
                }
                Event::Start(tag) => self.start(tag, next, events.starts_with_task()),
                Event::End(tag) => self.end(*tag),
                Event::Text(text) => self.text(text),
                Event::Code(code) => self.inline_code(code),
                Event::Html(source) | Event::InlineHtml(source) => self.raw_html(source),
                Event::HardBreak if self.picture.is_none() => {
                    self.child(true);
                    self.out.push_str("<br>\n");
                }
                Event::SoftBreak | Event::HardBreak => self.soft_break(),
                Event::Rule => {
                    self.block_in_item();
                    self.line();
                    self.out.push_str("<hr>\n");
                }
                Event::FootnoteReference(label) => self.cite(label),
                Event::TaskListMarker(done) => self.task_marker(*done),
                Event::InlineMath(math) | Event::DisplayMath(math) => self.text(math),
            }
        }
    }

    fn task_marker(&mut self, done: bool) {
        let (label, checked) = if done {
            ("Completed", " checked=\"\"")
        } else {
            ("Incomplete", "")
        };
        let _ = write!(
            self.out,
            "<input type=\"checkbox\" id=\"\" disabled=\"\" \
             class=\"task-list-item-checkbox\" aria-label=\"{label} task\"{checked}> "
        );
    }

    /// The output with every addition at its place, moved apart in the one buffer from its
    /// end to its start.
    fn finished(mut self) -> String {
        if self.additions.is_empty() {
            return self.out;
        }
        self.additions.sort_by_key(|addition| addition.at);
        let more: usize = self.additions.iter().map(|a| a.text.len()).sum();
        let mut bytes = self.out.into_bytes();
        let mut read = bytes.len();
        let mut write = read + more;
        bytes.resize(write, 0);
        for addition in self.additions.iter().rev() {
            let kept = read - addition.at;
            bytes.copy_within(addition.at..read, write - kept);
            write -= kept;
            read = addition.at;
            write -= addition.text.len();
            bytes[write..write + addition.text.len()].copy_from_slice(addition.text.as_bytes());
        }
        String::from_utf8(bytes)
            .unwrap_or_else(|broken| String::from_utf8_lossy(broken.as_bytes()).into_owned())
    }

    fn inline_code(&mut self, code: &str) {
        if let Some(picture) = &mut self.picture {
            picture.alt.push_str(code);
            return;
        }
        if let Some(heading) = &mut self.heading {
            heading.slug.push_str(code);
            heading.label.push_str(code);
        }
        self.child(true);
        let translated = self.translated();
        let _ = write!(self.out, "<code{translated}>");
        html::text(&mut self.out, code);
        self.out.push_str("</code>");
    }

    fn raw_html(&mut self, source: &str) {
        if self.picture.is_some() {
            return;
        }
        self.child(true);
        let linked = !self.links.is_empty();
        html::sanitize(&mut self.out, source, self.settings, &mut self.raw, linked);
    }

    fn soft_break(&mut self) {
        if let Some(picture) = &mut self.picture {
            picture.alt.push(' ');
            return;
        }
        if let Some(heading) = &mut self.heading {
            heading.slug.push(' ');
            heading.label.push(' ');
        }
        if self.settings.gfm {
            self.out.push_str("<br>\n");
        } else {
            self.child(false);
            self.out.push('\n');
        }
    }
}

/// The lines of `text` as the parser ends them: at a line feed, a carriage return or the two
/// together.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let end = rest.find(['\n', '\r']).unwrap_or(rest.len());
        let (line, after) = rest.split_at(end);
        rest = after
            .strip_prefix("\r\n")
            .or_else(|| after.get(1..))
            .unwrap_or("");
        Some(line)
    })
}

/// At least as many cells as the tables of `text` have once each row is as wide as its table:
/// every line under a line of dashes and bars, up to a blank line, counts as a row of the
/// widest such line above it.
fn table_cells(text: &str) -> usize {
    let mut cells = 0usize;
    let mut columns = 0usize;
    let space = |b: u8| matches!(b, b' ' | b'\t' | 0x0b | 0x0c);
    for line in lines(text) {
        let line = line.trim_start_matches([' ', '\t', '>']);
        if line.bytes().all(space) {
            columns = 0;
            continue;
        }
        if line
            .bytes()
            .all(|b| matches!(b, b'|' | b'-' | b':') || space(b))
        {
            columns = columns.max(line.split('|').count());
        }
        cells = cells.saturating_add(columns);
    }
    cells
}

const NOTE_NAME: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'<')
    .add(b'>')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

fn folded(label: &str) -> String {
    UniCase::unicode(label).to_folded_case()
}

/// The label of each footnote definition of `text` as it is written, by its folded form.
/// GitHub matches a reference in any case and names the note as its definition does.
fn note_labels(text: &str) -> HashMap<String, String> {
    let mut labels = HashMap::new();
    for line in lines(text) {
        let label = line
            .trim_start_matches([' ', '\t', '>'])
            .strip_prefix("[^")
            .and_then(|rest| rest.split_once("]:"))
            .map(|(label, _)| label);
        if let Some(label) = label {
            labels
                .entry(folded(label))
                .or_insert_with(|| label.to_owned());
        }
    }
    labels
}

fn run_of(text: &str) -> String {
    let mut first = DefaultHasher::new();
    text.hash(&mut first);
    let mut second = DefaultHasher::new();
    (text, text.len()).hash(&mut second);
    format!("{:016x}{:016x}", first.finish(), second.finish())
}

/// The HTML of the Markdown `text`, as the rules of `settings` write it.
pub(crate) fn render(text: &str, settings: &Settings<'_>) -> String {
    let replaced;
    let text = if text.contains('\0') {
        replaced = text.replace('\0', "\u{fffd}");
        replaced.as_str()
    } else {
        text
    };
    let mut options = Options::ENABLE_FOOTNOTES | Options::ENABLE_STRIKETHROUGH;
    if table_cells(text) <= MAX_TABLE_CELLS {
        options |= Options::ENABLE_TABLES;
    }
    if settings.gfm {
        options |= Options::ENABLE_TASKLISTS | Options::ENABLE_GFM;
    }
    let events = Merged {
        events: Parser::new_ext(text, options),
        held: None,
    };
    let mut writer = Writer {
        settings,
        out: String::with_capacity(text.len() + text.len() / 2),
        raw: Raw::default(),
        links: Vec::new(),
        spans: 0,
        children: Vec::new(),
        heading: None,
        picture: None,
        slugs: HashSet::new(),
        slug_counts: HashMap::new(),
        aligns: Vec::new(),
        cell: 0,
        part: Part::Outside,
        code: None,
        lists: Vec::new(),
        additions: Vec::new(),
        plain_alerts: Vec::new(),
        join_next: false,
        framed: false,
        marks: Vec::new(),
        notes: HashMap::new(),
        note_labels: note_labels(text),
        cited: Vec::new(),
        cited_places: HashMap::new(),
        run: run_of(text),
    };
    writer.events(events);
    if writer.raw.mark() > 0 {
        writer.line();
        writer.raw.close_to(&mut writer.out, 0);
        writer.out.push('\n');
    }
    writer.write_notes();
    let mut out = writer.finished();
    if settings.gfm {
        let kept = out.trim_end_matches('\n').len();
        out.truncate(kept);
    } else if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}
