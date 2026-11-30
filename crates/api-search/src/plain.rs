use comrak::arena_tree::NodeEdge;
use comrak::nodes::{AstNode, ListDelimType, ListType, NodeList, NodeValue, TableAlignment};
use comrak::{Arena, Options, parse_document};

const WIDTH: usize = 120;

/// Renders Markdown as the plain text that GitHub's search shows in text
/// matches: cmark-gfm's plain text output, wrapped at 120 columns.
pub(crate) fn plain_text(markdown: &str) -> String {
    render(markdown, Indent::Kept)
}

/// [`plain_text`] without the spaces that indent nested blocks, which a match of words does
/// not read and which a deep list repeats on every wrapped line.
pub(crate) fn unindented_plain_text(markdown: &str) -> String {
    render(markdown, Indent::Dropped)
}

#[derive(Default, PartialEq, Eq)]
enum Indent {
    #[default]
    Kept,
    Dropped,
}

fn render(markdown: &str, indent: Indent) -> String {
    let arena = Arena::new();
    let markdown = markdown.replace(['"', '\'', '&', '<', '>'], " ");
    let root = parse_document(&arena, &markdown, &options());
    let mut plain = Plain {
        begin_line: true,
        indent,
        ..Plain::default()
    };
    for edge in root.traverse() {
        match edge {
            NodeEdge::Start(node) => plain.node(node, true),
            NodeEdge::End(node) if !leaf(&node.data().value) => plain.node(node, false),
            NodeEdge::End(_) => {}
        }
    }
    if !plain.buf.ends_with('\n') {
        plain.buf.push('\n');
    }
    plain.buf
}

fn options() -> Options<'static> {
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.autolink = true;
    options.extension.footnotes = true;
    options
}

fn leaf(value: &NodeValue) -> bool {
    matches!(
        value,
        NodeValue::HtmlBlock(_)
            | NodeValue::ThematicBreak(_)
            | NodeValue::CodeBlock(_)
            | NodeValue::Text(_)
            | NodeValue::SoftBreak
            | NodeValue::LineBreak
            | NodeValue::Code(_)
            | NodeValue::HtmlInline(_)
    )
}

fn item<'a>(node: &'a AstNode<'a>) -> bool {
    matches!(
        node.data().value,
        NodeValue::Item(_) | NodeValue::TaskItem(_)
    )
}

fn list<'a>(node: &'a AstNode<'a>) -> Option<NodeList> {
    match &node.data().value {
        NodeValue::List(list) => Some(list.clone()),
        _ => None,
    }
}

fn tight_item<'a>(node: &'a AstNode<'a>) -> bool {
    item(node) && node.parent().and_then(list).is_some_and(|l| l.tight)
}

fn table_part(value: &NodeValue) -> bool {
    matches!(
        value,
        NodeValue::Table(_) | NodeValue::TableRow(_) | NodeValue::TableCell
    )
}

fn escapes_pipe<'a>(node: &'a AstNode<'a>) -> bool {
    !table_part(&node.data().value)
        && node
            .ancestors()
            .skip(1)
            .find_map(|a| match &a.data().value {
                v if table_part(v) => Some(true),
                NodeValue::Strikethrough(_) | NodeValue::TaskItem(_) => Some(false),
                _ => None,
            })
            .unwrap_or(false)
}

#[derive(Default)]
struct Plain {
    buf: String,
    prefix: String,
    column: usize,
    need_cr: u8,
    last_breakable: usize,
    begin_line: bool,
    no_linebreaks: bool,
    in_tight_list_item: bool,
    footnotes: usize,
    items: Vec<usize>,
    markers: Vec<usize>,
    indent: Indent,
}

impl Plain {
    fn push_prefix(&mut self) {
        if self.indent == Indent::Kept {
            self.buf.push_str(&self.prefix);
        }
    }

    fn cr(&mut self) {
        self.need_cr = self.need_cr.max(1);
    }

    fn blankline(&mut self) {
        self.need_cr = self.need_cr.max(2);
    }

    fn lit(&mut self, text: &str) {
        self.out(text, false, true, false);
    }

    fn out(&mut self, source: &str, wrap: bool, literal: bool, escape_pipe: bool) {
        let wrap = wrap && !self.no_linebreaks;
        if self.in_tight_list_item && self.need_cr > 1 {
            self.need_cr = 1;
        }
        let mut k = self.buf.len().checked_sub(1);
        while self.need_cr > 0 {
            match k {
                Some(at) if self.buf.as_bytes()[at] != b'\n' => {
                    self.buf.push('\n');
                    if self.need_cr > 1 {
                        self.push_prefix();
                    }
                }
                _ => k = k.and_then(|at| at.checked_sub(1)),
            }
            self.column = 0;
            self.last_breakable = 0;
            self.begin_line = true;
            self.need_cr -= 1;
        }
        let mut chars = source.chars().peekable();
        while let Some(c) = chars.next() {
            if self.begin_line {
                self.push_prefix();
                self.column = self.prefix.len();
            }
            if escape_pipe && c == '|' {
                self.buf.push('\\');
            }
            if c == ' ' && wrap {
                if !self.begin_line {
                    let space = self.buf.len();
                    self.buf.push(' ');
                    self.column += 1;
                    while chars.next_if_eq(&' ').is_some() {}
                    if !chars.peek().is_some_and(char::is_ascii_digit) {
                        self.last_breakable = space;
                    }
                }
            } else if literal && c == '\n' {
                self.buf.push('\n');
                self.column = 0;
                self.begin_line = true;
                self.last_breakable = 0;
            } else {
                self.buf.push(c);
                self.column += 1;
                self.begin_line = false;
            }
            if self.column > WIDTH && !self.begin_line && self.last_breakable > 0 {
                let remainder = self.buf.split_off(self.last_breakable + 1);
                self.buf.truncate(self.last_breakable);
                self.buf.push('\n');
                self.push_prefix();
                self.buf.push_str(&remainder);
                self.column = self.prefix.len() + remainder.len();
                self.last_breakable = 0;
            }
        }
    }

    fn node<'a>(&mut self, node: &'a AstNode<'a>, entering: bool) {
        let data = node.data();
        if entering {
            if let Some(parent) = node.parent().filter(|p| item(p)) {
                self.in_tight_list_item = tight_item(parent);
            }
            if item(node)
                && let Some(count) = self.items.last_mut()
            {
                *count += 1;
            }
        } else if matches!(data.value, NodeValue::List(_)) {
            self.in_tight_list_item = node.parent().is_some_and(tight_item);
        }
        match &data.value {
            NodeValue::Table(_) | NodeValue::ThematicBreak(_) => self.blankline(),
            NodeValue::TableRow(_) => {
                if entering {
                    self.cr();
                    self.lit("|");
                }
            }
            NodeValue::TableCell => self.cell(node, entering),
            NodeValue::Strikethrough(_) => self.lit("~"),
            NodeValue::TaskItem(task) => {
                if entering {
                    self.cr();
                    self.lit(if task.symbol.is_some() {
                        "- [x] "
                    } else {
                        "- [ ] "
                    });
                    self.prefix.push_str("  ");
                } else {
                    self.prefix.truncate(self.prefix.len().saturating_sub(2));
                    self.cr();
                }
            }
            NodeValue::List(_) => self.list(node, entering),
            NodeValue::Item(_) => self.item(node, entering),
            NodeValue::Heading(_) => {
                self.no_linebreaks = entering;
                if !entering {
                    self.blankline();
                }
            }
            NodeValue::CodeBlock(block) => {
                let first_in_item =
                    node.previous_sibling().is_none() && node.parent().is_some_and(item);
                if !first_in_item {
                    self.blankline();
                }
                self.out(&block.literal, false, true, escapes_pipe(node));
                self.blankline();
            }
            NodeValue::Paragraph => {
                if !entering {
                    self.blankline();
                }
            }
            NodeValue::Text(text) => self.out(text, true, false, escapes_pipe(node)),
            NodeValue::LineBreak => self.cr(),
            NodeValue::SoftBreak => self.out(" ", true, true, escapes_pipe(node)),
            NodeValue::Code(code) => self.out(&code.literal, true, true, escapes_pipe(node)),
            NodeValue::FootnoteReference(reference) => {
                if entering {
                    self.lit("[^");
                    self.lit(&reference.ix.to_string());
                    self.lit("]");
                }
            }
            NodeValue::FootnoteDefinition(_) => {
                if entering {
                    self.footnotes += 1;
                    self.lit("[^");
                    self.lit(&self.footnotes.to_string());
                    self.lit("]: ");
                    self.prefix.push_str("    ");
                } else {
                    self.prefix.truncate(self.prefix.len().saturating_sub(4));
                }
            }
            _ => {}
        }
    }

    fn list<'a>(&mut self, node: &'a AstNode<'a>, entering: bool) {
        if entering {
            self.items.push(0);
            return;
        }
        self.items.pop();
        let before_block = node.next_sibling().is_some_and(|n| {
            matches!(n.data().value, NodeValue::CodeBlock(_) | NodeValue::List(_))
        });
        if before_block {
            self.cr();
        }
    }

    fn item<'a>(&mut self, node: &'a AstNode<'a>, entering: bool) {
        if entering {
            let index = self.items.last().map_or(0, |count| count - 1);
            let marker = node
                .parent()
                .and_then(list)
                .map_or_else(String::new, |list| marker(&list, index));
            self.lit(&marker);
            self.prefix.push_str(&" ".repeat(marker.len()));
            self.markers.push(marker.len());
        } else {
            let width = self.markers.pop().unwrap_or_default();
            self.prefix
                .truncate(self.prefix.len().saturating_sub(width));
            self.cr();
        }
    }

    fn cell<'a>(&mut self, node: &'a AstNode<'a>, entering: bool) {
        if entering {
            self.lit(" ");
            return;
        }
        self.lit(" |");
        let row = node.parent();
        let header =
            row.is_some_and(|r| matches!(&r.data().value, NodeValue::TableRow(t) if t.header));
        if !header || node.next_sibling().is_some() {
            return;
        }
        let alignments = row
            .and_then(comrak::arena_tree::Node::parent)
            .and_then(|table| match &table.data().value {
                NodeValue::Table(t) => Some(t.alignments.clone()),
                _ => None,
            })
            .unwrap_or_default();
        self.cr();
        self.lit("|");
        for alignment in alignments {
            self.lit(match alignment {
                TableAlignment::None => " --- |",
                TableAlignment::Left => " :-- |",
                TableAlignment::Center => " :-: |",
                TableAlignment::Right => " --: |",
            });
        }
        self.cr();
    }
}

fn marker(list: &NodeList, index: usize) -> String {
    match list.list_type {
        ListType::Bullet => "  - ".to_owned(),
        ListType::Ordered => {
            let number = list.start + index;
            let delim = match list.delimiter {
                ListDelimType::Paren => ')',
                ListDelimType::Period => '.',
            };
            format!("{number}{delim}{}", if number < 10 { "  " } else { " " })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{plain_text, unindented_plain_text};
    use crate::search::words;

    #[test]
    fn the_unindented_text_has_the_words_of_the_plain_text() {
        // Given bodies whose lists, code blocks and footnotes indent the plain text
        let bodies = [
            format!("{}{}", "999999999. ".repeat(20), "word ".repeat(200)),
            "- a\n  - b\n    1. c\n\n       ```\n       code\n       ```\n\nsee[^1]\n\n\
             [^1]: note\n    more"
                .to_owned(),
        ];

        for body in bodies {
            // When the body renders with and without the indentation
            let indented = plain_text(&body);
            let unindented = unindented_plain_text(&body);

            // Then only whitespace differs
            assert!(unindented.len() < indented.len(), "{body:?}");
            assert_eq!(words(&unindented), words(&indented), "{body:?}");
        }
    }

    #[test]
    fn a_body_renders_as_the_plain_text_that_github_matches() {
        // Given octocat/Hello-World issue bodies whose whole text live GitHub gave as the
        // text-match fragment: issues 11193, 771, 11258, 6819, 4530, 11581 and 10723
        let rows = [
            (
                "I'm having a problem with the login button.",
                "I m having a problem with the login button.\n",
            ),
            (
                "Hey there!\r\n\r\nI have added a \"hello world\" code using javascript.",
                "Hey there!\n\nI have added a hello world code using javascript.\n",
            ),
            ("A mistake in README \n1. ", "A mistake in README 1.\n"),
            (
                "This PR adds my name to the README file to practice the fork-and-pull-request \
                 workflow as part of my Git collaboration lab.",
                "This PR adds my name to the README file to practice the fork-and-pull-request \
                 workflow as part of my Git collaboration\nlab.\n",
            ),
            (
                "I hit this failure when running the script in CI:\n\n```bash\n./build.sh \
                 --target ci\n# output: Error: exit code 2\n```\n\nExpected: success. Actual: \
                 exit 2.",
                "I hit this failure when running the script in CI:\n\n./build.sh --target ci\n\
                 # output: Error: exit code 2\n\nExpected: success. Actual: exit 2.\n",
            ),
            (
                "## Summary\n\n- Practice the GitHub fork and pull request workflow\n- Add a \
                 small note documenting the Chapter 00 exercise\n\n## Learning checklist\n\n\
                 - [x] Fork octocat/Hello-World\n- [x] Create a feature branch\n- [x] Commit \
                 and push\n- [x] Open a pull request",
                "Summary\n\n  - Practice the GitHub fork and pull request workflow\n  - Add a \
                 small note documenting the Chapter 00 exercise\n\nLearning checklist\n\n  \
                 - [x] Fork octocat/Hello-World\n  - [x] Create a feature branch\n  - [x] \
                 Commit and push\n  - [x] Open a pull request\n",
            ),
            (
                "This is a sample issue created using the CODEZEN_CREATE_ISSUE action.\n\n\
                 Steps to reproduce:\n1. Run the connector.\n2. Verify the issue is created.\n\n\
                 Expected result:\nA new GitHub issue should appear in the repository.",
                "This is a sample issue created using the CODEZEN_CREATE_ISSUE action.\n\n\
                 Steps to reproduce:\n\n1.  Run the connector.\n2.  Verify the issue is \
                 created.\n\nExpected result: A new GitHub issue should appear in the \
                 repository.\n",
            ),
        ];

        // Then each renders as the live fragment
        for (markdown, text) in rows {
            assert_eq!(plain_text(markdown), text, "{markdown:?}");
        }
    }

    #[test]
    fn a_table_renders_as_the_cmark_gfm_table_extension_writes_it() {
        // Given a table with left and right aligned columns, which the plain text renderer of
        // the cmark-gfm table extension writes row by row with an alignment row
        let markdown = "| a | b |\n|:--|--:|\n| 1 | 2 |";

        // Then the rows keep their cells and the alignments
        assert_eq!(
            plain_text(markdown),
            "| a | b |\n| :-- | --: |\n| 1 | 2 |\n"
        );
    }
}
