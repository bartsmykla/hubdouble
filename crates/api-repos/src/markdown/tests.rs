use super::{Lookup, Mentioned, Place, Referenced, short_description};

const WEB: &str = "https://github.com";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

struct Fixed;

impl Lookup for Fixed {
    fn account(&self, login: &str) -> Option<Mentioned> {
        match login {
            "alice" => Some(Mentioned {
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

    fn same_network(&self, owner: &str, repo: &str) -> bool {
        (owner, repo) == ("upstream", "tool")
    }

    fn issue_home(&self, owner: &str, repo: &str) -> Option<(String, String)> {
        ((owner, repo) == ("fork", "tool")).then(|| ("upstream".to_owned(), "tool".to_owned()))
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
        html("```text\nhi\n```"),
        "<div class=\"snippet-clipboard-content notranslate position-relative overflow-auto\" \
         data-snippet-clipboard-copy-content=\"hi\"><pre lang=\"text\" class=\"notranslate\">\
         <code>hi\n</code></pre></div>"
    );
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
fn relative_links_resolve_against_the_tag_and_other_hosts_get_nofollow() {
    assert_eq!(
        html("[docs](../docs/x.md) [up](./a/../b.md) [site](https://example.test)"),
        "<p><a href=\"/acme/public/blob/docs/x.md\">docs</a> \
         <a href=\"/acme/public/blob/v1.0.0/b.md\">up</a> \
         <a href=\"https://example.test\" rel=\"nofollow\">site</a></p>"
    );
}
