use super::{Lookup, Mentioned, Place, Referenced, short_description};

const WEB: &str = "https://github.com";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

struct Fixed;

impl Lookup for Fixed {
    fn account(&self, login: &str) -> Option<Mentioned> {
        match login {
            "alice" | "mona-cat_octo" => Some(Mentioned {
                organization: false,
            }),
            "acme" => Some(Mentioned { organization: true }),
            _ => None,
        }
    }

    fn issue(&self, owner: &str, repo: &str, number: i64) -> Option<Referenced> {
        match (owner, repo, number) {
            ("acme", "public", 1) => Some(Referenced {
                id: 101,
                pull: false,
            }),
            ("acme", "public", 2) => Some(Referenced {
                id: 102,
                pull: true,
            }),
            ("upstream", "tool", 5) => Some(Referenced {
                id: 105,
                pull: false,
            }),
            _ => None,
        }
    }

    fn commit(&self, owner: &str, repo: &str, prefix: &str) -> Option<String> {
        ((owner, repo) == ("acme", "public") && SHA.starts_with(prefix)).then(|| SHA.to_owned())
    }

    fn repository(&self, owner: &str, repo: &str) -> bool {
        matches!(
            (owner, repo),
            ("acme", "public") | ("upstream" | "fork", "tool")
        )
    }

    fn same_network(&self, owner: &str, repo: &str) -> bool {
        (owner, repo) == ("upstream", "tool")
    }

    fn issue_home(&self, owner: &str, repo: &str) -> Option<(String, String)> {
        ((owner, repo) == ("fork", "tool")).then(|| ("upstream".to_owned(), "tool".to_owned()))
    }

    fn renamed(&self, owner: &str, repo: &str) -> Option<(String, String)> {
        ((owner, repo) == ("acme", "old")).then(|| ("upstream".to_owned(), "tool".to_owned()))
    }
}

fn place<'a>(owner: &'a str, repo: &'a str) -> Place<'a> {
    Place {
        web: WEB,
        owner,
        repo,
        tag: "v1.0.0",
    }
}

fn short(body: &str) -> (String, bool) {
    short_description(body, &place("acme", "public"), &Fixed)
}

fn html(body: &str) -> String {
    short(body).0
}

fn issue_link(owner: &str, repo: &str, number: i64, id: i64, pull: bool, text: &str) -> String {
    let (kind, path) = if pull {
        ("pull_request", "pull")
    } else {
        ("issue", "issues")
    };
    format!(
        "<a class=\"issue-link js-issue-link\" data-error-text=\"Failed to load title\" \
         data-id=\"{id}\" data-permission-text=\"Title is private\" \
         data-url=\"{WEB}/{owner}/{repo}/issues/{number}\" data-hovercard-type=\"{kind}\" \
         data-hovercard-url=\"/{owner}/{repo}/{path}/{number}/hovercard\" \
         href=\"{WEB}/{owner}/{repo}/{path}/{number}\">{text}</a>"
    )
}

fn mention(login: &str, organization: bool) -> String {
    let (kind, hovercard) = if organization {
        ("organization", format!("/orgs/{login}/hovercard"))
    } else {
        ("user", format!("/users/{login}/hovercard"))
    };
    format!(
        "<a class=\"user-mention notranslate\" data-hovercard-type=\"{kind}\" \
         data-hovercard-url=\"{hovercard}\" data-octo-click=\"hovercard-link-click\" \
         data-octo-dimensions=\"link_type:self\" href=\"{WEB}/{login}\">@{login}</a>"
    )
}

#[test]
fn a_body_within_two_hundred_characters_stays_whole_and_a_longer_one_is_cut() {
    let a = "a".repeat(100);
    let b = "b".repeat(100);
    let cases = [
        (
            "Fixes **one** bug.".to_owned(),
            "<p>Fixes <strong>one</strong> bug.</p>".to_owned(),
            false,
        ),
        (
            "x".repeat(250),
            format!("<p>{}…</p>", "x".repeat(197)),
            true,
        ),
        (
            format!("{a}\n\n{b}"),
            format!("<p>{a}</p>\n<p>{}…</p>", "b".repeat(96)),
            true,
        ),
        (
            format!("{}\nb", "a".repeat(200)),
            format!("<p>{}</p>", "a".repeat(200)),
            true,
        ),
        (
            format!("{}\nbcd", "a".repeat(199)),
            format!("<p>{}<br>…</p>", "a".repeat(199)),
            true,
        ),
    ];
    for (body, expected, truncated) in cases {
        assert_eq!(short(&body), (expected, truncated), "{body}");
    }
}

#[test]
fn comments_leave_a_space_between_blocks_and_their_line_break_at_either_end() {
    assert_eq!(html("<!-- top -->\n## Title"), "\n<h2>Title</h2>");
    assert_eq!(
        html("One\n\n<!-- middle -->\n\nTwo"),
        "<p>One</p> <p>Two</p>"
    );
    assert_eq!(html("One\n\n<!-- end -->\n"), "<p>One</p>\n");
}

#[test]
fn whitespace_runs_collapse_outside_code_blocks_and_control_characters_go() {
    assert_eq!(html("v\u{b}2.0.0"), "<p>v\u{fffd}2.0.0</p>");
    assert_eq!(
        html("a  b\u{c}c\n\n```\nx  y\n```"),
        "<p>a bc</p>\n<div class=\"snippet-clipboard-content notranslate position-relative \
         overflow-auto\" data-snippet-clipboard-copy-content=\"x  y\"><pre class=\"notranslate\">\
         <code>x  y\n</code></pre></div>"
    );
}

#[test]
fn code_blocks_take_githubs_highlight_or_plain_form_by_language() {
    assert_eq!(
        html("```bash\nls\n```"),
        "<div class=\"highlight highlight-source-shell notranslate position-relative \
         overflow-auto\" data-snippet-clipboard-copy-content=\"ls\"><pre>ls</pre></div>"
    );
    assert_eq!(
        html("```jsonc\n{}\n```"),
        "<div class=\"highlight highlight-source-json-comments notranslate position-relative \
         overflow-auto\" data-snippet-clipboard-copy-content=\"{}\"><pre>{}</pre></div>"
    );
    assert_eq!(
        html("```text\nhi\n```"),
        "<div class=\"snippet-clipboard-content notranslate position-relative overflow-auto\" \
         data-snippet-clipboard-copy-content=\"hi\"><pre lang=\"text\" class=\"notranslate\">\
         <code>hi\n</code></pre></div>"
    );
}

#[test]
fn raw_html_keeps_only_the_elements_attributes_and_schemes_github_allows() {
    let cases = [
        (
            "a <script>alert(1)</script> <textarea>t</textarea> b",
            "<p>a &lt;script&gt;alert(1)&lt;/script&gt; &lt;textarea&gt;t&lt;/textarea&gt; b</p>",
        ),
        (
            "<div>\n<script/x>a</scriptx>b</script/x>c\n</div>\n\nend",
            "<div>\nc\n</div>\n<p>end</p>",
        ),
        (
            "<div>\n<style/x>e<b>f</b></style/x>g\n</div>\n\nend",
            "<div>\ne&lt;b&gt;f&lt;/b&gt;g\n</div>\n<p>end</p>",
        ),
        ("<!-->\n\nafter", "\n<p>after</p>"),
        ("a <!--> b <!---> c", "<p>a b c</p>"),
        (
            "<div>\nk<!-- a --!> b\n</div>\n\nend",
            "<div>\nk b\n</div>\n<p>end</p>",
        ),
        ("a <!-- x --!> b --> c", "<p>a b --&gt; c</p>"),
        (
            "<div>\n<script.x>a</script.x>b <b>c</b>\n</div>\n\nend",
            "<div>\nab <b>c</b>\n</div>\n<p>end</p>",
        ),
        (
            "<div>\n<style_x>a<b>b</b></style_x>c\n</div>\n\nend",
            "<div>\na<b>b</b>c\n</div>\n<p>end</p>",
        ),
        (
            "<div>\n<script\u{b}>a<b>b</b>\n</div>\n\nend",
            "<div>\na<b>b</b>\n</div>\n<p>end</p>",
        ),
        ("x <script\u{c}>z w", "<p>x</p>"),
        (
            "<a href=https://example.com/>text</a>",
            "<p><a href=\"https://example.com/\" rel=\"nofollow\">text</a></p>",
        ),
        ("<b/>hello</b>", "<p><b>hello</b></p>"),
        ("foo<wbr>bar <b>x</b>", "<p>foo<wbr>bar <b>x</b></p>"),
        (
            "<div>\n<textarea/x><b>hi</b>&amp;</textarea/x>t\n</div>\n\nend",
            "<div>\n&lt;b&gt;hi&lt;/b&gt;&amp;t\n</div>\n<p>end</p>",
        ),
        (
            "<div>\n<xmp/x><b>hi</b>&amp;</xmp/x>t\n</div>\n\nend",
            "<div>\n&lt;b&gt;hi&lt;/b&gt;&amp;amp;t\n</div>\n<p>end</p>",
        ),
        (
            "<div>\nk<plaintext/x><b>hi</b>\n</div>\n\nend",
            "<div>\nk&lt;b&gt;hi&lt;/b&gt;\n&lt;/div&gt;\n&lt;p&gt;end&lt;/p&gt;</div>",
        ),
        (
            "<p onclick=\"alert(1)\" class=\"x\" style=\"color: red\">t</p>",
            "<p>t</p>",
        ),
        ("<marquee>t</marquee>", "<p>t</p>"),
        ("## <small>1.0.0</small>", "<h2>1.0.0</h2>"),
        (
            "<h2 id=\"install\">t</h2>\n\n<h2 id=\"user-content-run\">r</h2>",
            "<h2 id=\"user-content-install\">t</h2>\n<h2 id=\"user-content-run\">r</h2>",
        ),
        (
            "<table>\n<tr>\n<td>x</td>\n</tr>\n</table>",
            "<table>\n<tbody><tr>\n<td>x</td>\n</tr></tbody>\n</table>",
        ),
        ("- a\n-\n", "<ul>\n<li>a</li>\n<li>\n</ul>"),
        ("<a href=\"javascript:alert(1)\">t</a>", "<p>t</p>"),
        ("<a href=\"java&#x09;script:alert(1)\">t</a>", "<p>t</p>"),
        ("<a href=\"data:text/html,x\">t</a>", "<p>t</p>"),
        (
            "<a href=\"JaVaScRiPt&colon;alert(1)\">w</a> [x](javascript:alert(1)) and \
             [y](ftp://e.test/) and <a href=\"ftp://e.test/\">z</a> <a>p</a> <a title=\"t\">q</a> \
             <a name=\"n\">t</a> <a id=\"i\">u</a> <a href=\"#top\">h</a>",
            "<p>w x and y and z p q <a name=\"user-content-n\">t</a> \
             <a id=\"user-content-i\">u</a> <a href=\"#top\">h</a></p>",
        ),
        (
            "<a href=\"https://example.test\" onmouseover=\"alert(1)\">t</a>",
            "<p><a href=\"https://example.test\" rel=\"nofollow\">t</a></p>",
        ),
    ];
    for (body, expected) in cases {
        assert_eq!(html(body), expected, "{body}");
    }
}

#[test]
fn character_references_in_raw_html_decode_as_html5_decodes_them() {
    let cases = [
        (
            "<div>\na &copy b &amp c &lt;d &colon; &QUOT; &notit; &noti &copyx &AMP &amp; \
             x&Tab;y&NewLine;z a&#13;b\n</div>",
            "<div>\na © b &amp; c &lt;d : \" ¬it; ¬i ©x &amp; &amp; x\ty\nz a\nb\n</div>",
        ),
        (
            "<div>\n1 &#65 2 &#x41z 3 &#0; 4 &#x80; 5 &#xD800; 6 &#x110000; 7 &#65;x 8 &COPY \
             9 &lt 10 &#; 11 &#x; 12 &#99999999999; 13 &#x9F; 15 &#x81;\n</div>",
            "<div>\n1 A 2 Az 3 \u{fffd} 4 € 5 \u{fffd} 6 \u{fffd} 7 Ax 8 © 9 &lt; 10 &amp;#; \
             11 &amp;#x; 12 \u{fffd} 13 Ÿ 15 \u{fffd}\n</div>",
        ),
        (
            "<div title=\"&#65 &lt=x &ltx &lt; &amp= a &copy b &notit; c &copyx d\">t</div>",
            "<div title=\"A &amp;lt=x &amp;ltx &lt; &amp;amp= a © b &amp;notit; c &amp;copyx d\">\
             t</div>",
        ),
    ];
    for (body, expected) in cases {
        assert_eq!(
            html(&format!("{body}\n\nend")),
            format!("{expected}\n<p>end</p>"),
            "{body}"
        );
    }
}

#[test]
fn a_filtered_tag_behind_a_form_feed_keeps_the_rest_of_the_body_as_text() {
    let cases = [
        ("xmp", "&amp;lt;/xmp&gt;"),
        ("iframe", "&amp;lt;/iframe&gt;"),
        ("noembed", "&amp;lt;/noembed&gt;"),
        ("noframes", "&amp;lt;/noframes&gt;"),
        ("plaintext", "&amp;lt;/plaintext&gt;"),
        ("textarea", "&lt;/textarea&gt;"),
        ("title", "&lt;/title&gt;"),
    ];
    for (tag, end) in cases {
        let body = format!("<div>\n<{tag}\u{c}>a<b>b</b></{tag}>c\n</div>\n\nend");
        assert_eq!(
            html(&body),
            format!(
                "<div>\na&lt;b&gt;b&lt;/b&gt;{end}c\n&lt;/div&gt;\n&lt;p&gt;end&lt;/p&gt;</div>"
            ),
            "{tag}"
        );
    }
}

#[test]
fn an_alert_quote_becomes_githubs_alert_box() {
    assert_eq!(
        html("> [!WARNING]\n> Do not run it."),
        "<div class=\"markdown-alert markdown-alert-warning\">\n<p class=\"markdown-alert-title\">\
         <svg data-component=\"Octicon\" class=\"octicon octicon-alert mr-2\" \
         viewbox=\"0 0 16 16\" version=\"1.1\" width=\"16\" height=\"16\" aria-hidden=\"true\">\
         </svg>Warning</p>\n<p>Do not run it.</p>\n</div>"
    );
}

#[test]
fn images_of_the_repository_go_with_their_link_and_others_open_in_a_new_tab() {
    assert_eq!(
        html("![logo](https://raw.githubusercontent.com/acme/public/main/a.png)"),
        "<p></p>"
    );
    assert_eq!(
        html("[![ci](https://img.shields.io/badge/acme/public)](https://ci.test)"),
        "<p></p>"
    );
    for src in [
        "https://raw.githubusercontent.com/acme/website/main/card.png",
        "https://github.com/user-attachments/assets/0e39eac6",
        "https://cdn.test/svg/public-setup.svg",
    ] {
        assert_eq!(html(&format!("![card]({src})")), "<p></p>", "{src}");
    }
    assert_eq!(html("[](#top) x"), "<p> x</p>");
    assert_eq!(
        html("![badge](https://img.shields.io/badge/ok-green)"),
        "<p><a target=\"_blank\" rel=\"noopener noreferrer nofollow\" \
         href=\"https://img.shields.io/badge/ok-green\"><img src=\"https://img.shields.io/badge/ok-green\" \
         alt=\"badge\" style=\"max-width: 100%;\"></a></p>"
    );
}

#[test]
fn mentions_issues_and_commits_link_as_github_links_them() {
    assert_eq!(
        html("@alice and @acme and @nobody"),
        format!(
            "<p>{} and {} and @nobody</p>",
            mention("alice", false),
            mention("acme", true)
        )
    );
    assert_eq!(
        html("@mona-cat_octo and @alice_octo, @mona-cat_octo-bar @mona-cat_octo-"),
        format!(
            "<p>{} and @alice_octo, @mona-cat_octo-bar @mona-cat_octo-</p>",
            mention("mona-cat_octo", false)
        )
    );
    assert_eq!(
        html("@alice..bob @alice.bob @alice...x @alice.-x @alice."),
        format!(
            "<p>{0}..bob @alice.bob {0}...x {0}.-x {0}.</p>",
            mention("alice", false)
        )
    );
    assert_eq!(
        html("[@alice](https://github.com/alice)"),
        "<p><a href=\"https://github.com/alice\">@alice</a></p>"
    );
    assert_eq!(
        html("#1 #2 #9"),
        format!(
            "<p>{} {} #9</p>",
            issue_link("acme", "public", 1, 101, false, "#1"),
            issue_link("acme", "public", 2, 102, true, "#2")
        )
    );
    assert_eq!(
        html("https://github.com/acme/public/issues/1"),
        format!(
            "<p>{}</p>",
            issue_link("acme", "public", 1, 101, false, "#1")
        )
    );
    let commit = format!("{WEB}/acme/public/commit/{SHA}");
    assert_eq!(
        html("0123456 and v-0123456"),
        format!(
            "<p><a class=\"commit-link\" data-hovercard-type=\"commit\" \
             data-hovercard-url=\"{commit}/hovercard\" href=\"{commit}\"><tt>0123456</tt></a> \
             and v-0123456</p>"
        )
    );
    let compare = "https://github.com/acme/public/compare/v1...v2";
    assert_eq!(
        html(compare),
        format!("<p><a class=\"commit-link\" href=\"{compare}\"><tt>v1...v2</tt></a></p>")
    );
    let tagged = "https://github.com/acme/public/compare/ui@1.0.0...cli@1.1.0";
    assert_eq!(
        html(tagged),
        format!("<p><a href=\"{tagged}\">{tagged}</a></p>")
    );
    let unknown_commit = format!("{WEB}/nobody/nothing/commit/{SHA}");
    let unknown_compare = format!("{WEB}/nobody/nothing/compare/v1...v2");
    assert_eq!(
        html(&format!("{unknown_commit} {unknown_compare}")),
        format!(
            "<p><a href=\"{unknown_commit}\">{unknown_commit}</a> \
             <a href=\"{unknown_compare}\">{unknown_compare}</a></p>"
        )
    );
    for (range, text) in [
        ("fb24b4cae8a1...de5cb390f8a0", "fb24b4c...de5cb39"),
        ("20261126...20261127", "2026112...2026112"),
        (
            "sdk/router/v1.0...sdk/router/v1.1",
            "sdk/router/v1.0...sdk/router/v1.1",
        ),
    ] {
        let url = format!("{WEB}/acme/public/compare/{range}");
        assert_eq!(
            html(&url),
            format!("<p><a class=\"commit-link\" href=\"{url}\"><tt>{text}</tt></a></p>")
        );
    }
    assert_eq!(
        html("https://github.com/acme/old/compare/v1...v2"),
        format!(
            "<p><a class=\"commit-link\" href=\"{WEB}/upstream/tool/compare/v1...v2\">\
             upstream/tool@<tt>v1...v2</tt></a></p>"
        )
    );
    let advisory = format!("{WEB}/acme/public/security/advisories/GHSA-h95j-g597-frvp");
    assert_eq!(
        html(&advisory),
        format!(
            "<p><a title=\"GHSA-h95j-g597-frvp\" href=\"{advisory}\">GHSA-h95j-g597-frvp</a></p>"
        )
    );
    assert_eq!(html("GHSA-aaaa-bbbb-cccc"), "<p>GHSA-aaaa-bbbb-cccc</p>");
}

#[test]
fn html_deeper_than_libxml2_allows_ends_where_the_limit_is_reached() {
    let body = format!("{}x", "<div>".repeat(10_000));
    assert_eq!(
        html(&body),
        format!("{}{}", "<div>".repeat(255), "</div>".repeat(255))
    );
}

#[test]
fn a_fork_without_issues_links_its_numbers_to_the_parent() {
    let (html, _) = short_description("Fixes #5", &place("fork", "tool"), &Fixed);
    assert_eq!(
        html,
        format!(
            "<p>Fixes {}</p>",
            issue_link("upstream", "tool", 5, 105, false, "upstream#5")
        )
    );
}

#[test]
fn a_raw_pre_rewrites_its_links_and_images_and_leaves_its_text_unlinked() {
    assert_eq!(
        html(
            "<pre><a href=\"https://example.test\">click</a> @alice #1 \
             <img src=\"https://img.shields.io/badge/ok-green\"></pre>"
        ),
        "<pre><a href=\"https://example.test\" rel=\"nofollow\">click</a> @alice #1 \
         <a target=\"_blank\" rel=\"noopener noreferrer nofollow\" \
         href=\"https://img.shields.io/badge/ok-green\"><img src=\"https://img.shields.io/badge/ok-green\" \
         style=\"max-width: 100%;\"></a></pre>"
    );
}

#[test]
fn table_rows_past_the_cut_of_a_large_body_leave_its_description_as_it_was() {
    let wide = format!("{}|\n{}|\n", "|h".repeat(100), "|-".repeat(100));
    let shapes = [
        ("|h|\n|-|\n".to_owned(), "|a|\n", 17_000),
        ("> |h|\n> |-|\n".to_owned(), "> a\n", 17_000),
        ("- |h|\n  |-|\n".to_owned(), "  a\n", 17_000),
        (wide, "a\n", 500),
    ];
    for (head, row, rows) in shapes {
        let small = format!("intro\n\n{head}{}", row.repeat(300));
        let large = format!("intro\n\n{head}{}", row.repeat(rows));
        assert_eq!(short(&large), short(&small), "{head}");
    }
}

#[test]
fn a_bare_carriage_return_before_rows_past_the_cut_still_ends_its_line() {
    let wide = format!("{}|\r{}|\r", "|h".repeat(400), "|-".repeat(400));
    let narrow = format!("|h|\r|-|\r{}", "|a|\r".repeat(300));
    let shapes = [(wide, "a\n", 200), (narrow, "|a|\n", 17_000)];
    for (head, row, rows) in shapes {
        for tail in ["\n  x\n", "\n[x]: https://example.test\n"] {
            let small = format!("[link][x]\n\n{head}{}{tail}", row.repeat(2));
            let large = format!("[link][x]\n\n{head}{}{tail}", row.repeat(rows));
            assert_eq!(short(&large), short(&small), "{row:?} {tail:?}");
        }
    }
}

#[test]
fn a_footnote_of_a_large_body_links_back_to_references_in_rows_past_the_cut() {
    let body = format!(
        "w[^a] w[^b]\n\n[^a]: note\n\n[^b]: |h|h|h|\n    |-|-|-|\n    x|y|[^a]\n{}{}",
        "    x\n".repeat(10_500),
        "    x|y|[^a]\n".repeat(3)
    );
    assert_eq!(html(&body).matches("href=\"#fnref-a").count(), 5);
}

#[test]
fn a_large_body_that_loses_table_rows_keeps_its_reference_link_budget() {
    let url = format!("https://example.test/{}", "p".repeat(979));
    let body = format!(
        "{}\n\n|h|\n|-|\n{}\n[x]: {url}\n",
        "[a][x]".repeat(110),
        "|aaaa|\n".repeat(17_000)
    );
    assert_eq!(html(&body).matches(&format!("href=\"{url}\"")).count(), 110);
}

#[test]
fn relative_links_resolve_against_the_tag_and_other_hosts_get_nofollow() {
    assert_eq!(
        html(
            "[docs](../docs/x.md) [up](./a/../b.md) [site](https://example.test) \
             [env](${URL}/x)"
        ),
        "<p><a href=\"/acme/public/blob/docs/x.md\">docs</a> \
         <a href=\"/acme/public/blob/v1.0.0/b.md\">up</a> \
         <a href=\"https://example.test\" rel=\"nofollow\">site</a> \
         <a href=\"/acme/public/blob/v1.0.0/$%7BURL%7D/x\">env</a></p>"
    );
}
