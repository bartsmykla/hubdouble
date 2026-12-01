use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::hash::{DefaultHasher, Hash, Hasher};

use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, Event, LinkType, Options, Parser, Tag, TagEnd,
};

use super::html::{self, Raw};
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

struct Note<'a> {
    label: String,
    events: Vec<Event<'a>>,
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
    lists: Vec<bool>,
    plain_alerts: Vec<bool>,
    join_next: bool,
    framed: bool,
    list_with_tasks: bool,
    marks: Vec<usize>,
    notes: &'s [Note<'a>],
    note_places: &'s HashMap<String, usize>,
    cited: Vec<(usize, usize)>,
    cited_places: HashMap<usize, usize>,
    run: String,
}

type Notes<'a> = (Vec<Note<'a>>, HashMap<String, usize>);

fn notes_of<'a>(events: Vec<Event<'a>>) -> (Vec<Event<'a>>, Notes<'a>) {
    let mut main = Vec::with_capacity(events.len());
    let mut notes: Vec<Note<'a>> = Vec::new();
    let mut places: HashMap<String, usize> = HashMap::new();
    let mut open: Option<(Note<'a>, usize)> = None;
    for event in events {
        match (&mut open, event) {
            (None, Event::Start(Tag::FootnoteDefinition(label))) => {
                open = Some((
                    Note {
                        label: label.to_string(),
                        events: Vec::new(),
                    },
                    0,
                ));
            }
            (None, event) => main.push(event),
            (Some((_, 0)), Event::End(TagEnd::FootnoteDefinition)) => {
                if let Some((note, _)) = open.take()
                    && !places.contains_key(&note.label)
                {
                    places.insert(note.label.clone(), notes.len());
                    notes.push(note);
                }
            }
            (Some((note, depth)), event) => {
                match &event {
                    Event::Start(_) => *depth += 1,
                    Event::End(_) => *depth = depth.saturating_sub(1),
                    _ => {}
                }
                note.events.push(event);
            }
        }
    }
    (main, (notes, places))
}

fn merged(parser: Parser<'_>) -> Vec<Event<'_>> {
    let mut events: Vec<Event<'_>> = Vec::new();
    let mut run: Option<String> = None;
    for event in parser {
        match (event, &mut run, events.last()) {
            (Event::Text(more), Some(run), _) => run.push_str(&more),
            (Event::Text(more), None, Some(Event::Text(last))) => {
                let mut joined = String::with_capacity(2 * (last.len() + more.len()));
                joined.push_str(last);
                joined.push_str(&more);
                events.pop();
                run = Some(joined);
            }
            (event, _, _) => {
                if let Some(run) = run.take() {
                    events.push(Event::Text(run.into()));
                }
                events.push(event);
            }
        }
    }
    if let Some(run) = run {
        events.push(Event::Text(run.into()));
    }
    for at in 1..events.len() {
        if let (Event::TaskListMarker(done), Event::End(TagEnd::Item | TagEnd::Paragraph)) =
            (&events[at - 1], &events[at])
        {
            events[at - 1] = Event::Text(if *done { "[x]" } else { "[ ]" }.into());
        }
    }
    events
}

/// The places in `events` of the lists that hold a task item of their own.
fn task_lists(events: &[Event<'_>]) -> HashSet<usize> {
    let mut with_tasks = HashSet::new();
    let mut open: Vec<usize> = Vec::new();
    for (at, event) in events.iter().enumerate() {
        match event {
            Event::Start(Tag::List(_)) => open.push(at),
            Event::End(TagEnd::List(_)) => {
                open.pop();
            }
            Event::TaskListMarker(_) => with_tasks.extend(open.last()),
            _ => {}
        }
    }
    with_tasks
}

fn starts_with_task(events: &[Event<'_>]) -> bool {
    matches!(
        events,
        [Event::TaskListMarker(_), ..]
            | [Event::Start(Tag::Paragraph), Event::TaskListMarker(_), ..]
    )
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
        if !self.settings.gfm {
            self.children.push(Children {
                start: self.out.len(),
                count: 0,
                first_element: false,
                last_element: false,
                last_text: false,
            });
        }
    }

    fn close_children(&mut self, block_follows: bool) {
        if self.settings.gfm {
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
            self.out.insert(children.start, '\n');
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
        let slug: String = text
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
            .map(|c| if c == ' ' { '-' } else { c })
            .collect();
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
        self.close_children(false);
        let content = self.out.split_off(heading.start);
        if content.is_empty() {
            let _ = writeln!(self.out, "<h{level}></h{level}>");
            return;
        }
        let slug = self.slug(&heading.slug);
        let _ = write!(
            self.out,
            "<div class=\"markdown-heading\"><h{level} class=\"heading-element\">{content}</h{level}>\
             <a id=\"user-content-{slug}\" class=\"anchor\" aria-label=\"Permalink: "
        );
        html::attribute(&mut self.out, &heading.label);
        let _ = writeln!(
            self.out,
            "\" href=\"#{slug}\"><span aria-hidden=\"true\" class=\"octicon octicon-link\"></span></a></div>"
        );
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
            &picture.target,
            &attributes,
            None,
            linked,
        );
    }

    fn note_name(&self, label: &str, reference: bool, again: usize) -> String {
        let mut name = String::from(if reference { "fnref-" } else { "fn-" });
        html::attribute(&mut name, label);
        if again > 1 {
            let _ = write!(name, "-{again}");
        }
        if self.settings.gfm {
            let _ = write!(name, "-{}", self.run);
        }
        name
    }

    fn cite(&mut self, label: &str) {
        let Some(&note) = self.note_places.get(label) else {
            self.text(&format!("[^{label}]"));
            return;
        };
        self.child(true);
        let cited = &mut self.cited;
        let place = *self.cited_places.entry(note).or_insert_with(|| {
            cited.push((note, 0));
            cited.len() - 1
        });
        self.cited[place].1 += 1;
        let again = self.cited[place].1;
        let target = self.note_name(label, false, 1);
        let own = self.note_name(label, true, again);
        let (prefix, described) = if self.settings.gfm {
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

    fn write_notes(&mut self) {
        let mut place = 0;
        while let Some(&(note, _)) = self.cited.get(place) {
            let notes = self.notes;
            let Note { label, events } = &notes[note];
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
            let own = self.note_name(label, false, 1);
            let _ = writeln!(self.out, "<li id=\"user-content-{own}\">");
            self.events(events);
            let count = self.cited[place].1;
            let (prefix, class) = if self.settings.gfm {
                ("user-content-", " class=\"data-footnote-backref\"")
            } else {
                ("", "")
            };
            let mut back = String::new();
            for again in 1..=count {
                let target = self.note_name(label, true, again);
                let number = place + 1;
                if again > 1 {
                    let _ = write!(
                        back,
                        " <a href=\"#{prefix}{target}\" data-footnote-backref=\"\" \
                         aria-label=\"Back to reference {number}-{again}\"{class}>↩<sup>{again}</sup></a>"
                    );
                } else {
                    let _ = write!(
                        back,
                        "<a href=\"#{prefix}{target}\" data-footnote-backref=\"\" \
                         aria-label=\"Back to reference {number}\"{class}>↩</a>"
                    );
                }
            }
            if self.out.ends_with("</p>\n") {
                let at = self.out.len() - "</p>\n".len();
                self.out.insert_str(at, &format!(" {back}"));
            } else {
                self.line();
                self.out.push_str(&back);
                self.out.push('\n');
            }
            self.out.push_str("</li>\n");
            place += 1;
        }
        if place > 0 {
            self.out.push_str("</ol>\n</section>\n");
        }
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

    fn start(&mut self, tag: &Tag<'a>, rest: &[Event<'a>]) {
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
                    let empty = matches!(rest.first(), Some(Event::End(TagEnd::BlockQuote(_))));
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
                if let [Event::Html(source), Event::End(TagEnd::HtmlBlock), ..] = rest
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
                if self.lists.last() == Some(&true) && starts_with_task(rest) {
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
        let tasks = std::mem::take(&mut self.list_with_tasks);
        self.lists.push(tasks);
        let name = if first.is_some() { "ol" } else { "ul" };
        let _ = write!(self.out, "<{name}");
        if let Some(first) = first.filter(|first| *first != 1) {
            let _ = write!(self.out, " start=\"{first}\"");
        }
        if tasks {
            self.out.push_str(" class=\"contains-task-list\"");
        } else {
            self.out.push_str(self.directed());
        }
        self.out.push_str(">\n");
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
            TagEnd::List(ordered) => {
                self.lists.pop();
                self.out
                    .push_str(if ordered { "</ol>\n" } else { "</ul>\n" });
            }
            TagEnd::Item => {
                let block_follows = self.out.ends_with('\n');
                self.close_children(block_follows);
                self.out.push_str("</li>\n");
            }
            TagEnd::Table => {
                if self.part == Part::Body {
                    self.out.push_str("</tbody>\n");
                }
                self.part = Part::Outside;
                self.out.push_str("</table>");
                if self.settings.gfm {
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
                self.close_children(false);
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

    fn events(&mut self, events: &[Event<'a>]) {
        let mut pictures = 0usize;
        let with_tasks = if self.settings.gfm {
            task_lists(events)
        } else {
            HashSet::new()
        };
        for (at, event) in events.iter().enumerate() {
            let rest = &events[at + 1..];
            self.list_with_tasks = with_tasks.contains(&at);
            match event {
                Event::Start(tag @ Tag::Image { .. }) => {
                    pictures += 1;
                    self.start(tag, rest);
                }
                Event::End(TagEnd::Image) => {
                    pictures = pictures.saturating_sub(1);
                    if pictures == 0 {
                        self.end_picture();
                    }
                }
                Event::Start(tag) => self.start(tag, rest),
                Event::End(tag) => self.end(*tag),
                Event::Text(text) => self.text(text),
                Event::Code(code) => self.inline_code(code),
                Event::Html(source) | Event::InlineHtml(source) => self.raw_html(source),
                Event::SoftBreak => self.soft_break(),
                Event::HardBreak => {
                    if self.picture.is_none() {
                        self.child(true);
                        self.out.push_str("<br>\n");
                    }
                }
                Event::Rule => {
                    self.block_in_item();
                    self.line();
                    self.out.push_str("<hr>\n");
                }
                Event::FootnoteReference(label) => self.cite(label),
                Event::TaskListMarker(done) => {
                    let (label, checked) = if *done {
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
                Event::InlineMath(math) | Event::DisplayMath(math) => self.text(math),
            }
        }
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

fn run_of(text: &str) -> String {
    let mut first = DefaultHasher::new();
    text.hash(&mut first);
    let mut second = DefaultHasher::new();
    (text, text.len()).hash(&mut second);
    format!("{:016x}{:016x}", first.finish(), second.finish())
}

/// The HTML of the Markdown `text`, as the rules of `settings` write it.
pub(crate) fn render(text: &str, settings: &Settings<'_>) -> String {
    let mut options =
        Options::ENABLE_TABLES | Options::ENABLE_FOOTNOTES | Options::ENABLE_STRIKETHROUGH;
    if settings.gfm {
        options |= Options::ENABLE_TASKLISTS | Options::ENABLE_GFM;
    }
    let (main, (notes, note_places)) = notes_of(merged(Parser::new_ext(text, options)));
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
        plain_alerts: Vec::new(),
        join_next: false,
        framed: false,
        list_with_tasks: false,
        marks: Vec::new(),
        notes: &notes,
        note_places: &note_places,
        cited: Vec::new(),
        cited_places: HashMap::new(),
        run: run_of(text),
    };
    writer.events(&main);
    if writer.raw.mark() > 0 {
        writer.line();
        writer.raw.close_to(&mut writer.out, 0);
        writer.out.push('\n');
    }
    writer.write_notes();
    let mut out = writer.out;
    if settings.gfm {
        let kept = out.trim_end_matches('\n').len();
        out.truncate(kept);
    } else if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}
