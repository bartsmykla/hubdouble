use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Deserialize;

use super::render::render;
use super::{Lookup, Mentioned, Referenced, Settings};

/// What `POST https://api.github.com/markdown` answered on 2026-12-01 for each text: in the
/// default mode, in `gfm` mode, and in `gfm` mode with the context `cli/cli`.
#[derive(Deserialize)]
struct Sample {
    text: String,
    markdown: Option<String>,
    gfm: Option<String>,
    gfm_ctx: Option<String>,
}

static LIVE: LazyLock<BTreeMap<String, Sample>> =
    LazyLock::new(|| serde_json::from_str(include_str!("testdata/live.json")).unwrap());

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Markdown,
    Gfm,
    GfmInContext,
}

/// The accounts and the issues of `cli/cli` that the samples name, as live GitHub knew them.
struct Github {
    context: bool,
}

impl Lookup for Github {
    fn account(&self, login: &str) -> Option<Mentioned> {
        let (login, organization) = match login.to_ascii_lowercase().as_str() {
            "octocat" => ("octocat", false),
            "cli" => ("cli", true),
            _ => return None,
        };
        Some(Mentioned {
            login: login.to_owned(),
            organization,
        })
    }

    fn issue(&self, repo: Option<(&str, &str)>, number: i64) -> Option<Referenced> {
        let named = match repo {
            Some((owner, name)) => {
                owner.eq_ignore_ascii_case("cli") && name.eq_ignore_ascii_case("cli")
            }
            None => self.context,
        };
        let (id, pull) = match number {
            1 if named => (502_407_912, true),
            2 if named => (503_598_192, false),
            _ => return None,
        };
        Some(Referenced {
            id,
            pull,
            owner: "cli".to_owned(),
            repo: "cli".to_owned(),
            number,
            in_context: self.context,
        })
    }
}

fn rendered(text: &str, mode: Mode) -> String {
    let context = mode == Mode::GfmInContext;
    render(
        text,
        &Settings {
            gfm: mode != Mode::Markdown,
            context,
            page: false,
            web: "https://github.com",
            lookup: &Github { context },
        },
    )
}

fn differing(names: &[&str], modes: &[Mode]) -> Vec<String> {
    let mut wrong = Vec::new();
    for name in names {
        let sample = &LIVE[*name];
        for mode in modes {
            let live = match mode {
                Mode::Markdown => &sample.markdown,
                Mode::Gfm => &sample.gfm,
                Mode::GfmInContext => &sample.gfm_ctx,
            };
            let live = live
                .as_ref()
                .unwrap_or_else(|| panic!("no {mode:?} sample of {name}"));
            let ours = rendered(&sample.text, *mode);
            if ours != *live {
                wrong.push(format!("{name} {mode:?}\n live {live:?}\n ours {ours:?}"));
            }
        }
    }
    wrong
}

fn assert_as_live(names: &[&str], modes: &[Mode]) {
    let wrong = differing(names, modes);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

const EVERY_MODE: [Mode; 3] = [Mode::Markdown, Mode::Gfm, Mode::GfmInContext];

#[test]
fn blocks_and_inlines_are_written_as_github_writes_them_in_every_mode() {
    // Given live samples of paragraphs, breaks, lists, quotes, rules, tables, code and emphasis

    // When each is rendered in the default mode, in gfm mode and in gfm mode with a context
    // Then each is the live answer: a soft break is a line break only in gfm mode, code is
    // marked `notranslate` there, and blocks are `dir="auto"` with a context
    assert_as_live(
        &[
            "strong",
            "softbreak",
            "hardbreak",
            "br1",
            "br_trail",
            "nl",
            "list",
            "loose",
            "li1",
            "o_start",
            "b_list",
            "q_nested",
            "hr",
            "table",
            "tb1",
            "strike",
            "k_del",
            "strong_nest",
            "code_html",
            "fence_unknown",
            "f_empty",
            "tab",
            "escape",
            "entity",
            "ent",
            "lt",
            "linkref",
        ],
        &EVERY_MODE,
    );
}

#[test]
fn a_heading_of_the_default_mode_has_an_anchor_from_its_text() {
    // Given live samples of headings: with emphasis, a link, code, letters outside ASCII, an
    // emoji name, no text, and the same text three times

    // When each is rendered
    // Then the default mode frames each with an anchor whose id is the text in lower case
    // without punctuation, numbered when it repeats, and gfm mode writes the heading alone
    assert_as_live(
        &[
            "heading",
            "setext",
            "h_em",
            "h_link",
            "h_code",
            "h_unicode",
            "h_levels",
            "h_empty",
            "h_emoji",
            "h_dup",
            "longheading",
        ],
        &EVERY_MODE,
    );
}

#[test]
fn an_element_of_the_default_mode_with_mixed_children_gets_lines_of_its_own() {
    // Given a live sample of list items, a quote and table cells that start or end with an
    // element beside text

    // When it is rendered in each mode
    // Then the default mode breaks the line after the start tag and before the end tag of
    // such an item or cell, as the live answer does, and gfm mode does not
    assert_as_live(&["li_rule", "tb_inline"], &[Mode::Markdown]);
    assert_as_live(&["li_rule_gfm", "tb_inline"], &[Mode::Gfm]);
}

#[test]
fn task_lists_are_read_only_in_gfm_mode() {
    // Given live samples of task items: nested, in an ordered list, in a loose list, with a
    // capital X, without text and without a space

    // When each is rendered
    // Then gfm mode writes a disabled checkbox for each item that is a task, and the default
    // mode keeps the brackets as text
    assert_as_live(&["tasks", "tk1", "t_para", "t_nested"], &EVERY_MODE);
}

#[test]
fn alerts_are_read_only_in_gfm_mode_and_only_alone_on_the_first_line() {
    // Given live samples of the five alerts, one in lower case, one with text after the
    // marker, one with two paragraphs, one without content and one with an unknown name

    // When each is rendered
    // Then gfm mode writes an alert with its icon and title for a marker that stands alone
    // above some content, and a quote otherwise, as the default mode always does
    assert_as_live(
        &[
            "alert",
            "a_note",
            "a_tip",
            "a_important",
            "a_warning",
            "a_caution",
            "a_lower",
            "a_title",
            "a_multi",
            "a_empty",
            "al1",
            "al2",
            "al3",
            "al4",
        ],
        &EVERY_MODE,
    );
}

#[test]
fn footnotes_are_numbered_by_their_first_reference() {
    // Given live samples of footnotes: one, two with a repeated reference and an unused
    // definition, one of two paragraphs, one that ends in a list, a reference without a
    // definition and a definition without a reference

    // When each is rendered in the default mode
    // Then the notes follow the text in the order of their first reference, each with a link
    // back for every reference, and an unused or unknown one leaves nothing or its text
    assert_as_live(
        &["quote", "fn1", "fn_multi", "fn_para", "fn4"],
        &[Mode::Markdown],
    );
    assert_as_live(&["fn2", "fn3"], &EVERY_MODE);
}

#[test]
fn a_footnote_label_matches_in_any_case() {
    // Given references `NOTE` and `Note` to the note `note`, whose live answer of 2026-12-01
    // is below
    let text = "Case [^NOTE] and [^Note].\n\n[^note]: The text.";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then both are references to the one note, under its name in lower case
    assert_eq!(
        html,
        "<p>Case <sup><a href=\"#fn-note\" id=\"user-content-fnref-note\" data-footnote-ref=\"\">1</a></sup> and <sup><a href=\"#fn-note\" id=\"user-content-fnref-note-2\" data-footnote-ref=\"\">1</a></sup>.</p>\n<section data-footnotes=\"\">\n<ol>\n<li id=\"user-content-fn-note\">\n<p>The text. <a href=\"#fnref-note\" data-footnote-backref=\"\" aria-label=\"Back to reference 1\">↩</a> <a href=\"#fnref-note-2\" data-footnote-backref=\"\" aria-label=\"Back to reference 1-2\">↩<sup>2</sup></a></p>\n</li>\n</ol>\n</section>\n"
    );
}

#[test]
fn a_footnote_is_named_as_its_definition_writes_it() {
    // Given a note `ReleaseNotes` cited in that and in lower case, and numeric references
    // without their `;` in a raw block, whose live answer of 2026-12-01 is below
    let text = "A[^ReleaseNotes] b[^releasenotes]\n\n[^ReleaseNotes]: The text.\n\n<div>Threshold &#62 10 &#x41z</div>";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then both references name the note as its definition writes it, and each numeric
    // reference is its character
    assert_eq!(
        html,
        "<p>A<sup><a href=\"#fn-ReleaseNotes\" id=\"user-content-fnref-ReleaseNotes\" data-footnote-ref=\"\">1</a></sup> b<sup><a href=\"#fn-ReleaseNotes\" id=\"user-content-fnref-ReleaseNotes-2\" data-footnote-ref=\"\">1</a></sup></p>\n<div>Threshold &gt; 10 Az</div>\n<section data-footnotes=\"\">\n<ol>\n<li id=\"user-content-fn-ReleaseNotes\">\n<p>The text. <a href=\"#fnref-ReleaseNotes\" data-footnote-backref=\"\" aria-label=\"Back to reference 1\">↩</a> <a href=\"#fnref-ReleaseNotes-2\" data-footnote-backref=\"\" aria-label=\"Back to reference 1-2\">↩<sup>2</sup></a></p>\n</li>\n</ol>\n</section>\n"
    );
}

#[test]
fn a_footnote_label_is_folded_and_its_name_is_escaped() {
    // Given a note `Straße` cited as written and as `STRASSE`, and notes named in other
    // scripts and with marks, whose live answer of 2026-12-01 is below
    let text = "a[^Straße] b[^STRASSE] c[^résumé] d[^脚注] e[^a b]x [^A_b.c~d]\n\n[^Straße]: one\n[^résumé]: two\n[^脚注]: three\n[^A_b.c~d]: four";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then both spellings cite the one note, and each name is percent-escaped in ids and links
    assert_eq!(
        html,
        "<p>a<sup><a href=\"#fn-Stra%C3%9Fe\" id=\"user-content-fnref-Stra%C3%9Fe\" data-footnote-ref=\"\">1</a></sup> b<sup><a href=\"#fn-Stra%C3%9Fe\" id=\"user-content-fnref-Stra%C3%9Fe-2\" data-footnote-ref=\"\">1</a></sup> c<sup><a href=\"#fn-r%C3%A9sum%C3%A9\" id=\"user-content-fnref-r%C3%A9sum%C3%A9\" data-footnote-ref=\"\">2</a></sup> d<sup><a href=\"#fn-%E8%84%9A%E6%B3%A8\" id=\"user-content-fnref-%E8%84%9A%E6%B3%A8\" data-footnote-ref=\"\">3</a></sup> e[^a b]x <sup><a href=\"#fn-A_b.c~d\" id=\"user-content-fnref-A_b.c~d\" data-footnote-ref=\"\">4</a></sup></p>\n<section data-footnotes=\"\">\n<ol>\n<li id=\"user-content-fn-Stra%C3%9Fe\">\n<p>one <a href=\"#fnref-Stra%C3%9Fe\" data-footnote-backref=\"\" aria-label=\"Back to reference 1\">↩</a> <a href=\"#fnref-Stra%C3%9Fe-2\" data-footnote-backref=\"\" aria-label=\"Back to reference 1-2\">↩<sup>2</sup></a></p>\n</li>\n<li id=\"user-content-fn-r%C3%A9sum%C3%A9\">\n<p>two <a href=\"#fnref-r%C3%A9sum%C3%A9\" data-footnote-backref=\"\" aria-label=\"Back to reference 2\">↩</a></p>\n</li>\n<li id=\"user-content-fn-%E8%84%9A%E6%B3%A8\">\n<p>three <a href=\"#fnref-%E8%84%9A%E6%B3%A8\" data-footnote-backref=\"\" aria-label=\"Back to reference 3\">↩</a></p>\n</li>\n<li id=\"user-content-fn-A_b.c~d\">\n<p>four <a href=\"#fnref-A_b.c~d\" data-footnote-backref=\"\" aria-label=\"Back to reference 4\">↩</a></p>\n</li>\n</ol>\n</section>\n"
    );
}

#[test]
fn the_id_of_a_footnote_reference_is_in_lower_case_in_gfm_mode() {
    // Given a note `Straße` cited as `STRASSE` and a note with marks in its name, where live
    // GitHub answered on 2026-12-01 with the ids `user-content-fnref-stra%c3%9fe-<run>` and
    // `user-content-fnref-r%c3%a9sum%c3%a9!$&amp;+-<run>` for the two references
    let text = "a[^STRASSE] c[^Résumé!$&+]\n\n[^Straße]: one\n[^résumé!$&+]: two";

    // When it is rendered in `gfm` mode
    let html = rendered(text, Mode::Gfm);

    // Then the id of each reference is in lower case, and every link and the id of each note
    // keep the name as its definition writes it
    for expected in [
        "href=\"#user-content-fn-Stra%C3%9Fe-",
        "id=\"user-content-fnref-stra%c3%9fe-",
        "<li id=\"user-content-fn-Stra%C3%9Fe-",
        "href=\"#user-content-fnref-Stra%C3%9Fe-",
        "href=\"#user-content-fn-r%C3%A9sum%C3%A9!$&amp;+-",
        "id=\"user-content-fnref-r%c3%a9sum%c3%a9!$&amp;+-",
    ] {
        assert!(html.contains(expected), "{expected} in {html}");
    }
}

#[test]
fn raw_code_in_a_heading_is_part_of_its_anchor() {
    // Given headings with raw `code`, `b` and `kbd` elements, whose live answer of 2026-12-01
    // is below
    let text =
        "## Build <code>cargo</code> projects\n\n## A <b>bold</b> &amp; <kbd>k&amp;y</kbd> x";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then the text of each element is in the anchor and in its label
    assert_eq!(
        html,
        "<div class=\"markdown-heading\"><h2 class=\"heading-element\">Build <code>cargo</code> projects</h2><a id=\"user-content-build-cargo-projects\" class=\"anchor\" aria-label=\"Permalink: Build cargo projects\" href=\"#build-cargo-projects\"><span aria-hidden=\"true\" class=\"octicon octicon-link\"></span></a></div>\n<div class=\"markdown-heading\"><h2 class=\"heading-element\">A <b>bold</b> &amp; <kbd>k&amp;y</kbd> x</h2><a id=\"user-content-a-bold--ky-x\" class=\"anchor\" aria-label=\"Permalink: A bold &amp; k&amp;y x\" href=\"#a-bold--ky-x\"><span aria-hidden=\"true\" class=\"octicon octicon-link\"></span></a></div>\n"
    );
}

#[test]
fn links_keep_only_the_schemes_that_github_keeps() {
    // Given live samples of links: to GitHub, relative, to an anchor, to a mail address, with
    // a script, FTP, IRC and data scheme, with characters to escape and with a title

    // When each is rendered
    // Then a link outside the web host is `nofollow`, a link with another scheme than http,
    // https, mailto or xmpp loses its tag and keeps its text, and the address is escaped
    assert_as_live(
        &[
            "l_github", "l_rel", "l_anchor", "l_mailto", "l_js", "l_ftp", "l_esc", "ln1",
        ],
        &EVERY_MODE,
    );
    assert_as_live(&["ln2"], &[Mode::Markdown]);
}

#[test]
fn bare_addresses_become_links() {
    // Given live samples of bare web and mail addresses, with punctuation after them, in
    // brackets, with other schemes and in angle brackets

    // When each is rendered
    // Then http, https and www addresses and mail addresses are links without their trailing
    // punctuation, and an FTP address stays text
    assert_as_live(
        &[
            "autolink",
            "al_punct",
            "al_scheme",
            "al_email",
            "au1",
            "au2",
        ],
        &EVERY_MODE,
    );
}

#[test]
fn emoji_names_are_replaced_where_live_github_replaces_them() {
    // Given live samples of emoji names: alone, in a row, in emphasis and links, in code,
    // unknown, after a letter, after a bracket, and in a text that holds such a name

    // When each is rendered
    // Then a name becomes its character, or the image of one of GitHub's own, unless a name
    // of the same text follows a letter or a bracket, which leaves the whole text as it is
    assert_as_live(
        &[
            "emoji", "e_code", "e_word", "e1", "e2", "e3", "e4", "e5", "e6", "e7", "e8", "e10",
            "e11", "e12", "e13", "e14",
        ],
        &EVERY_MODE,
    );
}

#[test]
fn raw_html_keeps_the_elements_and_attributes_of_the_allow_list() {
    // Given live samples of raw HTML: allowed and unknown elements, the filtered ones such as
    // `iframe` and `style`, event handlers, `id`, `name`, `class` and `style` attributes, a
    // comment, an unclosed element and Markdown inside a block element

    // When each is rendered
    // Then unknown tags and attributes are gone with their text kept, a filtered tag is text,
    // `id` and `name` get the `user-content-` prefix, an unclosed element ends with its
    // paragraph, and gfm mode marks raw code `notranslate`
    assert_as_live(
        &[
            "s_details",
            "s_span",
            "s_a",
            "s_iframe",
            "s_unknown",
            "s_align",
            "s_kbd",
            "s_unbalanced",
            "s_style",
            "s_block",
            "html1",
            "html2",
            "html4",
            "html5",
            "html6",
            "cm",
            "p_html_inline",
        ],
        &EVERY_MODE,
    );
    assert_as_live(&["pre_html"], &[Mode::Gfm]);
}

#[test]
fn a_raw_link_keeps_its_escaped_address_and_an_anchor_its_name() {
    // Given raw links whose live answer of 2026-12-01 is below: one with an escaped `&` in its
    // address, two anchors with only an `id` or a `name`, and one with a script address
    let text = "<a href=\"http://x.com/?a=1&amp;b=2\">q</a> <a id=\"top\"></a> <a name=\"n\">t</a> <a href=\"javascript:x\" id=\"j\">j</a>";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then the address is escaped once, the anchors stay with a prefixed name, and the script
    // address is gone while its anchor stays
    assert_eq!(
        html,
        "<p><a href=\"http://x.com/?a=1&amp;b=2\" rel=\"nofollow\">q</a> <a id=\"user-content-top\"></a> <a name=\"user-content-n\">t</a> <a id=\"user-content-j\">j</a></p>\n"
    );
}

#[test]
fn a_raw_element_left_open_ends_with_the_document() {
    // Given a `div` that is never closed, which live GitHub answered on 2026-12-01 with
    // `<div>\n<p>text</p>\n</div>` in the default mode
    let text = "<div>\n\ntext";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then the element is closed after the last block
    assert_eq!(html, "<div>\n<p>text</p>\n</div>\n");
}

#[test]
fn a_repeated_raw_attribute_keeps_its_first_value() {
    // Given raw tags that repeat an attribute, whose live answer of 2026-12-01 kept the first
    let text = "<a href=\"https://a.com\" href=\"https://b.com\">d</a> <span title=\"a\" title=\"b\">t</span>";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then each attribute is written once, with its first value
    assert_eq!(
        html,
        "<p><a href=\"https://a.com\" rel=\"nofollow\">d</a> <span title=\"a\">t</span></p>\n"
    );
}

#[test]
fn a_picture_keeps_its_sources_for_each_theme() {
    // Given GitHub's documented theme-aware image, whose live answer of 2026-12-01 is below,
    // and an image whose alternative text has a hard line break
    let picture = "<picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"dark.png\"><img alt=\"logo\" src=\"light.png\"></picture>";
    let broken = "![A line  \nbreak](a.png)";

    // When each is rendered in the default mode
    let themed = rendered(picture, Mode::Markdown);
    let alt = rendered(broken, Mode::Markdown);

    // Then the source keeps `media` and `srcset` inside GitHub's frame, the attributes of the
    // image keep their order, and the line break is a space
    assert_eq!(
        themed,
        "<p><themed-picture data-catalyst-inline=\"true\"><picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"dark.png\"><a target=\"_blank\" rel=\"noopener noreferrer\" href=\"light.png\"><img alt=\"logo\" src=\"light.png\" style=\"max-width: 100%;\"></a></picture></themed-picture></p>\n"
    );
    assert_eq!(
        alt,
        "<p><a target=\"_blank\" rel=\"noopener noreferrer\" href=\"a.png\"><img src=\"a.png\" alt=\"A line break\" style=\"max-width: 100%;\"></a></p>\n"
    );
}

#[test]
fn a_text_with_more_table_cells_than_the_bound_is_rendered_without_tables() {
    // Given a text of 100 tables of 600 columns whose 60 rows have one cell each, which
    // pulldown-cmark fills to 3.6 million cells, and one small table
    let wide = format!(
        "{}\n{}\n{}\n",
        "a|".repeat(600),
        "-|".repeat(600),
        "b|\n".repeat(60)
    );
    let many = wide.repeat(100);
    let small = "a|b\n-|-\n1|2\n";

    // When each is rendered in gfm mode
    let unread = rendered(&many, Mode::Gfm);
    let read = rendered(small, Mode::Gfm);

    // Then the first has no table and stays near the size of its text, and the second has one
    assert!(!unread.contains("<table"));
    assert!(unread.len() < 2 * many.len(), "{}", unread.len());
    assert!(read.contains("<table role=\"table\">"), "{read}");
}

#[test]
fn a_raw_tag_over_several_lines_of_a_block_is_one_tag() {
    // Given an image and a link whose tags run over lines inside block elements, whose live
    // answer of 2026-12-01 is below
    let text = "<p align=\"center\">\n  <img\n    src=\"a.png\"\n    width=\"100\">\n</p>\n\n<div>\n  <a\n    href=\"/x\">link</a>\n</div>";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then each tag is read whole
    assert_eq!(
        html,
        "<p align=\"center\">\n  <a target=\"_blank\" rel=\"noopener noreferrer\" href=\"a.png\"><img src=\"a.png\" width=\"100\" style=\"max-width: 100%;\"></a>\n</p>\n<div>\n  <a href=\"/x\">link</a>\n</div>\n"
    );
}

#[test]
fn a_nul_character_cannot_add_an_attribute_to_an_image() {
    // Given images whose alternative text, title and raw attributes hold U+0000 before text
    // that reads as attributes
    let texts = [
        "![a\u{0} src=x onerror=alert(1) ](y)",
        "![a](y \"t\u{0} src=x onerror=alert(1) \")",
        "<img alt=\"\u{0} src=x onerror=alert(1) \" src=\"y\">",
        "<img title=\"\u{0}\" src=\"y\" alt=\"\u{0} onerror=alert(1) \">",
    ];

    // When each is rendered in each mode
    let rendered: Vec<String> = texts
        .iter()
        .flat_map(|text| EVERY_MODE.map(|mode| rendered(text, mode)))
        .collect();

    // Then each image has one address, and the text stays inside its quoted value
    for html in rendered {
        assert_eq!(html.matches(" src=\"y\"").count(), 1, "{html}");
        assert!(!html.contains("\" src=x"), "{html}");
        assert!(!html.contains("\" onerror"), "{html}");
        assert!(!html.contains('\u{0}'), "{html}");
    }
}

#[test]
fn the_table_bound_counts_rows_as_the_parser_ends_lines() {
    // Given 20 tables of 362 columns with 724 one-cell rows each, written with carriage
    // returns alone, with a row of no-break spaces under each delimiter row, and with a
    // vertical tab in each delimiter row
    let table = |end: &str, first_row: &str, delimiter: &str| {
        format!(
            "{}{end}{}{end}{first_row}{}{end}",
            "a|".repeat(362),
            delimiter.repeat(362),
            format!("x{end}").repeat(724)
        )
        .repeat(20)
    };
    let texts = [
        table("\r", "", "-|"),
        table("\n", "\u{a0}\n", "-|"),
        table("\n", "", "-\u{b}|"),
        table("\r\n", "", "-|"),
    ];

    // When each is rendered in the default mode
    let rendered: Vec<String> = texts
        .iter()
        .map(|text| rendered(text, Mode::Markdown))
        .collect();

    // Then none is read as tables, so no answer holds the millions of filled cells
    for (html, text) in rendered.iter().zip(&texts) {
        assert!(!html.contains("<table"));
        assert!(html.len() < 4 * text.len(), "{}", html.len());
    }
}

#[test]
fn a_heading_anchor_keeps_marks_and_drops_other_numbers() {
    // Given headings with a Thai tone mark, a combining accent, a superscript and a fraction,
    // whose live anchors of 2026-12-01 were `เก่ง` and `café---a_b`
    let text = "# เก่ง\n\n# Cafe\u{301} ² ½ a_b\n";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then the anchors keep the marks, as Ruby's word characters do, and drop `²` and `½`
    assert!(html.contains("href=\"#เก่ง\""), "{html}");
    assert!(html.contains("href=\"#cafe\u{301}---a_b\""), "{html}");
}

#[test]
fn a_heading_anchor_keeps_the_join_controls() {
    // Given a heading with an emoji that a zero-width joiner holds together, and a Persian
    // word with a zero-width non-joiner, whose live anchors of 2026-12-01 kept both
    let text = "## 👨\u{200d}💻 About\n\n## می\u{200c}خواهم\n";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then each anchor has its join control and nothing of the emoji
    assert!(html.contains("href=\"#\u{200d}-about\""), "{html}");
    assert!(html.contains("href=\"#می\u{200c}خواهم\""), "{html}");
}

#[test]
fn a_heading_whose_anchor_is_empty_has_an_empty_id() {
    // Given a heading of an emoji alone, which the live README of `devsforge/marketplace`
    // rendered on 2026-12-06 as `<a id="" class="anchor" aria-label="Permalink: 🎨" href="#">`
    let text = "### 🎨\n";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then its anchor has an empty id and links to `#`
    assert!(
        html.contains("<a id=\"\" class=\"anchor\" aria-label=\"Permalink: 🎨\" href=\"#\">"),
        "{html}"
    );
}

#[test]
fn a_delimiter_row_counts_each_of_its_columns_for_the_table_bound() {
    // Given a table of two columns whose second delimiter is a colon alone, which the parser
    // accepts, with 199 000 one-cell rows: 398 000 cells once the rows are filled
    let text = format!("a|b\n---|:\n{}", "x\n".repeat(199_000));

    // When it is rendered in the default mode
    let html = rendered(&text, Mode::Markdown);

    // Then it is past the bound of 200 000 cells and read without tables
    assert!(!html.contains("<table"));
}

#[test]
fn a_cite_with_a_script_address_is_dropped() {
    // Given quotes whose `cite` is a script address, a web address and a mail address, which
    // live GitHub answered on 2026-12-01 with the web address alone
    let text = "<blockquote cite=\"javascript:alert(1)\">x</blockquote>\n\n<q cite=\"https://example.com/a\">y</q><q cite=\"mailto:a@b.co\">z</q>";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then only the web address stays
    assert_eq!(
        html,
        "<blockquote>x</blockquote>\n<p><q cite=\"https://example.com/a\">y</q><q>z</q></p>\n"
    );
}

#[test]
fn a_numeric_character_reference_in_a_raw_address_is_read() {
    // Given raw links whose address writes `&` as a decimal and as a hexadecimal reference,
    // whose live answer of 2026-12-01 is below
    let text = "<a href=\"https://example.com/search?a=1&#38;b=2\">q</a> <a href=\"/x?a=1&#x26;b=2\">r</a>";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then each address has its `&`, escaped once, so that no part of it becomes a fragment
    assert_eq!(
        html,
        "<p><a href=\"https://example.com/search?a=1&amp;b=2\" rel=\"nofollow\">q</a> <a href=\"/x?a=1&amp;b=2\">r</a></p>\n"
    );
}

#[test]
fn raw_code_is_literal_and_the_text_of_a_raw_block_is_filtered() {
    // Given a reference, a mention and an emoji name inside raw inline `code`, and inside a raw
    // `details` block, whose live answers of 2026-12-01 are below
    let comment = "x <code>#2 @octocat :smile:</code> y\n\n<details>\n<summary>:smile: sum @octocat</summary>\n#2 @octocat https://example.com :+1:\n</details>";
    let file = "<details>\n<summary>:smile: sum @octocat</summary>\n#2 https://example.com :+1: a &amp; b\n</details>";

    // When the first is rendered in gfm mode with a context and the second in the default mode
    let in_context = rendered(comment, Mode::GfmInContext);
    let default = rendered(file, Mode::Markdown);

    // Then the code is literal; the block has its emoji in both modes, its mention and its
    // reference in gfm mode, and its bare address as a link only in the default mode
    assert_eq!(
        in_context,
        "<p dir=\"auto\">x <code class=\"notranslate\">#2 @octocat :smile:</code> y</p>\n<details>\n<summary>😄 sum <a class=\"user-mention notranslate\" data-hovercard-type=\"user\" data-hovercard-url=\"/users/octocat/hovercard\" data-octo-click=\"hovercard-link-click\" data-octo-dimensions=\"link_type:self\" href=\"https://github.com/octocat\">@octocat</a></summary>\n<a class=\"issue-link js-issue-link\" data-error-text=\"Failed to load title\" data-id=\"503598192\" data-permission-text=\"Title is private\" data-url=\"https://github.com/cli/cli/issues/2\" data-hovercard-type=\"issue\" data-hovercard-url=\"/cli/cli/issues/2/hovercard\" href=\"https://github.com/cli/cli/issues/2\">#2</a> <a class=\"user-mention notranslate\" data-hovercard-type=\"user\" data-hovercard-url=\"/users/octocat/hovercard\" data-octo-click=\"hovercard-link-click\" data-octo-dimensions=\"link_type:self\" href=\"https://github.com/octocat\">@octocat</a> https://example.com 👍\n</details>"
    );
    assert_eq!(
        default,
        "<details>\n<summary>😄 sum @octocat</summary>\n#2 <a href=\"https://example.com\" rel=\"nofollow\">https://example.com</a> 👍 a &amp; b\n</details>\n"
    );
}

#[test]
fn a_picture_of_gfm_mode_and_a_source_set_follow_live_github() {
    // Given a themed picture in gfm mode, and a picture whose sources name two files, an FTP
    // address and an image without an address, whose live answers of 2026-12-01 are below
    let themed = "<picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"dark.png\"><img alt=\"logo\" src=\"light.png\"></picture>";
    let sources = "<picture><source srcset=\"wide.png 1x, wide-hd.png 2x\"><source srcset=\"ftp://x/a.png\"><img alt=\"x\"></picture>";

    // When the first is rendered in gfm mode and the second in the default mode
    let comment = rendered(themed, Mode::Gfm);
    let file = rendered(sources, Mode::Markdown);

    // Then the image of the comment has no link and no style, a source set keeps its first
    // web or relative address, and an image without an address has no `src`
    assert_eq!(
        comment,
        "<p><themed-picture data-catalyst-inline=\"true\"><picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"dark.png\"><img alt=\"logo\" src=\"light.png\"></picture></themed-picture></p>"
    );
    assert_eq!(
        file,
        "<p><themed-picture data-catalyst-inline=\"true\"><picture><source srcset=\"wide.png\"><source><a target=\"_blank\" rel=\"noopener noreferrer\" href=\"\"><img alt=\"x\" style=\"max-width: 100%;\"></a></picture></themed-picture></p>\n"
    );
}

#[test]
fn a_raw_table_left_open_is_closed_with_its_frame() {
    // Given a raw table that nothing closes inside a paragraph, in gfm mode, and a raw table
    // in a file of a repository page
    let text = "a <table> b";
    let page = super::file("<table><tr><td>c</td></tr></table>", "https://github.com");

    // When the first is rendered in gfm mode
    let comment = rendered(text, Mode::Gfm);

    // Then the frame of the table ends where the table ends, so that no element stays open
    // (live GitHub also moves the table out of the paragraph, a recorded difference), and the
    // page frames a raw table as live GitHub frames a table there, without a role
    assert!(
        comment.ends_with("</table></markdown-accessiblity-table></p>"),
        "{comment}"
    );
    assert_eq!(
        comment.matches("<markdown-accessiblity-table>").count(),
        1,
        "{comment}"
    );
    assert_eq!(
        page,
        "<markdown-accessiblity-table><table><tr><td>c</td></tr></table></markdown-accessiblity-table>\n"
    );
}

#[test]
fn the_text_of_a_raw_block_is_read_through_its_character_references() {
    // Given a raw block with bare addresses that hold `&` and `&amp;`, named and numeric
    // references, an unknown reference and a lone `&` and `>`, whose live answer of 2026-12-01
    // is below
    let text = "<div>https://example.com/?a=1&b=2 https://example.com/?c=1&amp;d=2 &copy; &amp;lt; &nbsp;&#64;&#x41;&bogus; & x > y</div>";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then each link has its whole query, each reference is the character it stands for, and
    // what is left of `&`, `<` and `>` is escaped again
    assert_eq!(
        html,
        "<div><a href=\"https://example.com/?a=1&amp;b=2\" rel=\"nofollow\">https://example.com/?a=1&amp;b=2</a> <a href=\"https://example.com/?c=1&amp;d=2\" rel=\"nofollow\">https://example.com/?c=1&amp;d=2</a> © &amp;lt; \u{a0}@A&amp;bogus; &amp; x &gt; y</div>\n"
    );
}

#[test]
fn a_numeric_reference_of_a_raw_block_to_a_c1_control_is_read_as_windows_1252() {
    // Given a raw block with the references `&#0;` and `&#128;` to `&#150;` that the live
    // README of `ddopson/underscore-cli` holds in its raw `<pre><code>`, rendered on 2026-12-06
    let text = "<pre><code>&#0;&#128;&#129;&#130;&#131;&#143;&#144;&#145;&#148;&#150;</code></pre>";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then each reads as that README did: the characters of windows-1252 where it has one,
    // and U+FFFD for `&#0;` and the C1 controls it leaves out
    assert!(
        html.contains("<code>\u{FFFD}€\u{FFFD}‚ƒ\u{FFFD}\u{FFFD}‘”–</code>"),
        "{html}"
    );
}

#[test]
fn a_numeric_reference_of_a_raw_block_to_a_c0_control_is_read_as_a_replacement_character() {
    // Given a raw block with the references `&#1;` to `&#6;`, `&#21;` and `&#9;` that the live
    // README of `ddopson/underscore-cli` holds in its raw `<pre><code>`, rendered on 2026-12-06
    let text = "<pre><code>a&#1;b&#2;c&#3;d&#4;e&#6;f&#21;g&#9;h</code></pre>";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then each control reads as U+FFFD, as that README did, and the tab stays a tab
    assert!(
        html.contains("<code>a\u{FFFD}b\u{FFFD}c\u{FFFD}d\u{FFFD}e\u{FFFD}f\u{FFFD}g\th</code>"),
        "{html}"
    );
}

#[test]
fn a_source_set_keeps_what_live_github_keeps() {
    // Given sources with one address and a density, with a leading space, with two addresses
    // and with a script address, whose live answer of 2026-12-01 is below
    let text = "<picture><source srcset=\"logo.png 2x\"><source srcset=\" a.png 1x\"><source srcset=\"a.png, b.png 2x\"><source srcset=\"javascript:x 2x\"><img src=\"i.png\"></picture>";

    // When it is rendered in the default mode
    let html = rendered(text, Mode::Markdown);

    // Then a value without a comma stays whole, one with a comma keeps its first address, and
    // a script address is dropped
    assert_eq!(
        html,
        "<p><themed-picture data-catalyst-inline=\"true\"><picture><source srcset=\"logo.png 2x\"><source srcset=\"a.png 1x\"><source srcset=\"a.png\"><source><a target=\"_blank\" rel=\"noopener noreferrer\" href=\"i.png\"><img src=\"i.png\" style=\"max-width: 100%;\"></a></picture></themed-picture></p>\n"
    );
}

#[test]
fn the_text_of_a_refused_raw_link_and_of_raw_code_is_escaped_and_not_linked() {
    // Given a raw link with a script address around a bare address, and raw inline code and a
    // raw link with `&` and `>`, whose live answers of 2026-12-01 are below
    let refused = "<div>\n<a href=\"javascript:alert(1)\">y https://example.com</a> z\n</div>";
    let escaped = "x <code>a & b > c &copy;</code> <a href=\"/x\">p & q</a>";

    // When each is rendered in the default mode
    let block = rendered(refused, Mode::Markdown);
    let inline = rendered(escaped, Mode::Markdown);

    // Then the link is gone and its address stays text, and the code and the link have their
    // text escaped once
    assert_eq!(block, "<div>\ny https://example.com z\n</div>\n");
    assert_eq!(
        inline,
        "<p>x <code>a &amp; b &gt; c ©</code> <a href=\"/x\">p &amp; q</a></p>\n"
    );
}

#[test]
fn a_refused_raw_link_ends_with_its_paragraph_and_keeps_emoji() {
    // Given a raw link with a script address that nothing closes, before a paragraph with a
    // bare address, an emoji name and an image, and raw links in a block with emoji names,
    // whose live answers of 2026-12-01 are below
    let open = "<a href=\"javascript:x\">click\n\nhttps://example.com :smile: ![i](/i.png)";
    let block = "<div><a href=\"/y\">:smile: &amp;</a> <a href=\"tel:1\">:tada:</a></div>";

    // When each is rendered in the default mode
    let after = rendered(open, Mode::Markdown);
    let named = rendered(block, Mode::Markdown);

    // Then the refused link ends with its paragraph, so the next one has its link and its
    // image frame, and an emoji name inside a kept or a refused raw link is its character
    assert_eq!(
        after,
        "<p>click</p>\n<p><a href=\"https://example.com\" rel=\"nofollow\">https://example.com</a> 😄 <a target=\"_blank\" rel=\"noopener noreferrer\" href=\"/i.png\"><img src=\"/i.png\" alt=\"i\" style=\"max-width: 100%;\"></a></p>\n"
    );
    assert!(named.contains("<a href=\"/y\">😄 &amp;</a> 🎉"), "{named}");
}

#[test]
fn images_link_to_themselves() {
    // Given live samples of an image with a relative address, one on GitHub's own host and
    // one with a data address

    // When each is rendered
    // Then each is inside a link to itself that opens a new tab, and the data address is
    // dropped
    assert_as_live(&["i_rel", "i_github", "i_data"], &EVERY_MODE);
}

#[test]
fn mentions_and_issue_references_are_links_only_in_gfm_mode() {
    // Given live samples that name the user octocat, the organization cli, a team, an unknown
    // user, and issues of cli/cli by number, by `GH-` and by `owner/repo#number`, in text, in
    // code and in a link

    // When each is rendered
    // Then gfm mode links an account and an `owner/repo#number` that exist, a bare number
    // only with the context of its repository, and the default mode links none
    assert_as_live(
        &[
            "refs",
            "r_missing_user",
            "r_org",
            "r_missing_issue",
            "r_gh",
            "r_code",
            "r_word",
            "r_email",
        ],
        &EVERY_MODE,
    );
    assert_as_live(&["user_case"], &[Mode::Gfm]);
    assert_as_live(&["team"], &[Mode::GfmInContext]);
}

#[test]
fn an_image_of_another_host_is_not_proxied() {
    // Given the live sample `[a](http://x.com "t") ![img](http://x.com/i.png "alt t")`, whose
    // image GitHub serves through its image proxy
    let text = "[a](http://x.com \"t\") ![img](http://x.com/i.png \"alt t\")";

    // When it is rendered
    let html = rendered(text, Mode::Markdown);

    // Then it is the live answer with the address of the image in place of the proxy's, and
    // without `data-canonical-src`, as `docs/fidelity.md` records
    assert_eq!(
        html,
        "<p><a href=\"http://x.com\" title=\"t\" rel=\"nofollow\">a</a> <a target=\"_blank\" rel=\"noopener noreferrer nofollow\" href=\"http://x.com/i.png\"><img src=\"http://x.com/i.png\" alt=\"img\" title=\"alt t\" style=\"max-width: 100%;\"></a></p>\n"
    );
}

#[test]
fn a_raw_image_alone_on_a_line_stands_in_a_paragraph() {
    // Given the live sample of an `img` tag with a height, an event handler and a class
    let text =
        "<img src=\"https://example.com/a.png\" alt=\"a\" height=\"5\" onerror=\"x\" class=\"c\">";

    // When it is rendered in gfm mode with a context
    let html = rendered(text, Mode::GfmInContext);

    // Then it is the live answer but for the proxy: in a paragraph, linked to itself, without
    // the handler and the class, and no taller than its height
    assert_eq!(
        html,
        "<p dir=\"auto\"><a target=\"_blank\" rel=\"noopener noreferrer nofollow\" href=\"https://example.com/a.png\"><img src=\"https://example.com/a.png\" alt=\"a\" height=\"5\" style=\"max-width: 100%; height: auto; max-height: 5px;\"></a></p>"
    );
}

#[test]
fn a_fence_of_a_known_language_is_framed_without_colors() {
    // Given the live sample of a Rust fence, a fence without a language and an indented block
    let text = "```rust\nfn main() {}\n```\n\n```\nplain <b>\n```\n\n    indented\n";

    // When it is rendered in the default mode and in gfm mode with a context
    let file = rendered(text, Mode::Markdown);
    let comment = rendered(text, Mode::GfmInContext);

    // Then each is the live answer without the `pl-` spans of GitHub's highlighter, as
    // `docs/fidelity.md` records
    assert_eq!(
        file,
        "<div class=\"highlight highlight-source-rust\"><pre>fn main() {}</pre></div>\n<pre><code>plain &lt;b&gt;\n</code></pre>\n<pre><code>indented\n</code></pre>\n"
    );
    assert_eq!(
        comment,
        "<div class=\"highlight highlight-source-rust\" dir=\"auto\"><pre class=\"notranslate\">fn main() {}</pre></div>\n<pre class=\"notranslate\"><code class=\"notranslate\">plain &lt;b&gt;\n</code></pre>\n<pre class=\"notranslate\"><code class=\"notranslate\">indented\n</code></pre>"
    );
}

#[test]
fn the_notes_of_gfm_mode_carry_one_run_identifier() {
    // Given the live sample `a[^1]`, whose ids GitHub ends with 32 hex digits that change
    // with each request
    let text = "a[^1]\n\n[^1]: note\n\nafter";

    // When it is rendered in gfm mode
    let html = rendered(text, Mode::Gfm);

    // Then it has the frame of the live answer, and one identifier in every id and link
    let run = html
        .split_once("#user-content-fn-1-")
        .and_then(|(_, rest)| rest.get(..32))
        .unwrap_or_else(|| panic!("no note link in {html}"));
    assert!(run.bytes().all(|b| b.is_ascii_hexdigit()), "{run}");
    assert_eq!(
        html.replace(run, "RUN"),
        "<p>a<sup><a href=\"#user-content-fn-1-RUN\" id=\"user-content-fnref-1-RUN\" data-footnote-ref=\"\" aria-describedby=\"footnote-label\">1</a></sup></p>\n<p>after</p>\n<section data-footnotes=\"\" class=\"footnotes\"><h2 id=\"footnote-label\" class=\"sr-only\">Footnotes</h2>\n<ol>\n<li id=\"user-content-fn-1-RUN\">\n<p>note <a href=\"#user-content-fnref-1-RUN\" data-footnote-backref=\"\" aria-label=\"Back to reference 1\" class=\"data-footnote-backref\">↩</a></p>\n</li>\n</ol>\n</section>"
    );
}

#[test]
fn a_text_without_content_renders_nothing() {
    // Given an empty text and one of spaces, which live GitHub answered with an empty body

    // When each is rendered in each mode
    let rendered: Vec<String> = ["", "   "]
        .into_iter()
        .flat_map(|text| EVERY_MODE.map(|mode| rendered(text, mode)))
        .collect();

    // Then each is empty
    assert!(rendered.iter().all(String::is_empty), "{rendered:?}");
}

#[test]
fn broken_and_hostile_markup_renders_in_every_mode() {
    // Given texts with unfinished tags, attributes, links, names and references, letters of
    // more than one byte beside each marker, and texts of the largest size that repeat one
    // marker
    let size = 400 * 1024;
    let mut texts: Vec<String> = [
        "<",
        "<a",
        "<a href=",
        "<a href=\"x",
        "<a href='é",
        "<é>",
        "</",
        "</é",
        "<!--",
        "<!é",
        "<?é",
        "<img src=é height=é>",
        "<b é=\"é\" é>é",
        "é:é:é :é: :+1:é é:+1:",
        "é@é.é é@ @é #é é#1 é/é#1 gh-é GH-1é",
        "https://é www.é http://é.é/é).,;&é; https://x.com/&amp;",
        "wwwé hé Hé gé",
        "[é](<é) ![é](é \"é\") [^é] [^é]: é",
        "| é |\n|-|\n| é | é |",
        "- [ ] é\n- [x]\n> [!NOTE]\n> é",
        "# é\n\n# é\n\n#\n\n# :é:",
        "```é\né\n```\n\n```rust é\n```",
        "\u{0} \u{feff} \u{202e}",
    ]
    .map(str::to_owned)
    .to_vec();
    for unit in [
        ")",
        "(",
        "<b>",
        "</i>",
        "<a href=x>",
        ":",
        ":+1:",
        "@a ",
        "#1 ",
        "a@b.co ",
        "www.a.b ",
        "http://a.b)",
        "[^1]",
        "[^a]: b\n\n",
        "* ",
        "> ",
        "_a ",
        "&a;",
        "<!--",
        "| a ",
        "<div>\n\n",
        "hé",
        "wé",
        "_www.a..",
        "~www.",
        "(http://a..",
        "a@b..",
        "@a/",
        "x/y#1z ",
        "<a b ",
        "<a x=\"",
        "<p title=\"&#1&#1",
        "<p title=\"&#x&#x",
        "&#1&#1",
        "<div>&a&a",
        "<div>&amp;&amp;",
        "<a x='\" ",
    ] {
        texts.push(unit.repeat(size / unit.len()));
    }
    texts.push(format!("{}x", "- ".repeat(size / 2 - 1)));
    texts.push(format!("{}[ ] x", "- ".repeat(size / 2 - 4)));
    for unit in ["<a ", "<a =", "<a x=\"y\" ", "<a x='", "<a>", "</a "] {
        texts.push(format!("<div {}", unit.repeat(size / unit.len() - 2)));
        texts.push(format!("<div {}>", unit.repeat(size / unit.len() - 2)));
    }
    texts.push(format!("http://a.b/{}", ")".repeat(size - 16)));
    texts.push(format!("{}@b.co", "a".repeat(size - 16)));
    texts.push(format!("{}\n\n{}", "[^1]".repeat(40_000), "[^1]: n"));

    // When each is rendered in each mode
    let lengths: Vec<usize> = texts
        .iter()
        .flat_map(|text| EVERY_MODE.map(|mode| rendered(text, mode).len()))
        .collect();

    // Then each gives an answer
    assert_eq!(lengths.len(), 3 * texts.len());
}
