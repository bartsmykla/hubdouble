use std::collections::HashMap;
use std::sync::LazyLock;

use super::dom::{Element, Node};
use super::sanitize::{element, merge_text, scheme};
use super::{Lookup, Place};

const SKIPPED_PARENTS: [&str; 5] = ["pre", "code", "a", "style", "script"];
const LOGIN_MAX: usize = 39;
const REPO_MAX: usize = 100;
const SNIPPET: &str = "snippet-clipboard-content notranslate position-relative overflow-auto";
const HIGHLIGHT_TAIL: &str = " notranslate position-relative overflow-auto";
static LANGUAGES: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| {
    include_str!("languages.tsv")
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .collect()
});

const ALERTS: [(&str, &str, &str); 5] = [
    ("note", "Note", "info"),
    ("tip", "Tip", "light-bulb"),
    ("important", "Important", "report"),
    ("warning", "Warning", "alert"),
    ("caution", "Caution", "stop"),
];

fn alert(mut quote: Element) -> Node {
    let Some(at) = quote.children.iter().position(|n| !super::blank(Some(n))) else {
        return Node::Element(quote);
    };
    let Some(Node::Element(p)) = quote.children.get_mut(at) else {
        return Node::Element(quote);
    };
    let found = match p.children.as_slice() {
        [Node::Text(marker), rest @ ..] if p.name == "p" => {
            let breaks = match rest {
                [] => true,
                [Node::Element(br), ..] => br.name == "br",
                _ => false,
            };
            marker
                .strip_prefix("[!")
                .and_then(|m| m.strip_suffix(']'))
                .and_then(|kind| ALERTS.iter().find(|(k, ..)| k.eq_ignore_ascii_case(kind)))
                .filter(|_| breaks)
        }
        _ => None,
    };
    let Some(&(kind, title, icon)) = found else {
        return Node::Element(quote);
    };
    p.children.drain(..p.children.len().min(2));
    if let Some(Node::Text(t)) = p.children.first_mut()
        && let Some(after) = t.strip_prefix('\n')
    {
        let after = after.to_owned();
        if after.is_empty() {
            p.children.remove(0);
        } else {
            *t = after;
        }
    }
    let svg = element(
        "svg",
        &[
            ("data-component", "Octicon"),
            ("class", &format!("octicon octicon-{icon} mr-2")),
            ("viewbox", "0 0 16 16"),
            ("version", "1.1"),
            ("width", "16"),
            ("height", "16"),
            ("aria-hidden", "true"),
        ],
        Vec::new(),
    );
    let heading = element(
        "p",
        &[("class", "markdown-alert-title")],
        vec![svg, Node::Text(title.to_owned())],
    );
    let mut rest = quote.children.split_off(at);
    if matches!(rest.first(), Some(Node::Element(p)) if p.children.is_empty()) {
        rest.remove(0);
        if super::blank(rest.first()) {
            rest.remove(0);
        }
    }
    let mut children = quote.children;
    children.push(heading);
    children.extend(rest);
    element(
        "div",
        &[("class", &format!("markdown-alert markdown-alert-{kind}"))],
        children,
    )
}

fn scope(lang: &str) -> Option<&'static str> {
    let lang = lang.to_lowercase();
    LANGUAGES
        .get(lang.as_str())
        .or_else(|| {
            lang.split(',')
                .next()
                .and_then(|first| LANGUAGES.get(first))
        })
        .copied()
}

struct Linker<'a, L> {
    place: &'a Place<'a>,
    lookup: &'a L,
}

enum Reference {
    Issue {
        owner: String,
        repo: String,
        number: i64,
    },
    Commit {
        owner: String,
        repo: String,
        sha: String,
    },
    Compare {
        owner: String,
        repo: String,
        range: String,
    },
    Advisory(String),
}

fn advisory_id(s: &str) -> bool {
    s.strip_prefix("GHSA-").is_some_and(|rest| {
        let parts: Vec<&str> = rest.split('-').collect();
        parts.len() == 3
            && parts.iter().all(|p| {
                p.len() == 4
                    && p.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            })
    })
}

fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn ends_word(rest: &str) -> bool {
    rest.chars().next().is_none_or(|c| !word(c))
}

fn name_char(c: char) -> bool {
    word(c) || c == '.' || c == '-'
}

fn hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn run(s: &str, max: usize, keep: impl Fn(char) -> bool) -> Option<usize> {
    match s.char_indices().take(max + 1).find(|(_, c)| !keep(*c)) {
        Some((at, _)) => Some(at),
        None => s.chars().nth(max).is_none().then_some(s.len()),
    }
}

fn login_len(s: &str) -> usize {
    let mut len = 0;
    for (at, c) in s.char_indices() {
        if c.is_ascii_alphanumeric() || (c == '-' && at > 0) {
            len = at + 1;
        } else {
            break;
        }
    }
    let shortcode = s[len..].strip_prefix('_').map_or(0, |rest| {
        rest.bytes().take_while(u8::is_ascii_alphanumeric).count()
    });
    if len > 0 && (3..=8).contains(&shortcode) {
        len + 1 + shortcode
    } else {
        len
    }
}

impl<L: Lookup> Linker<'_, L> {
    fn same_repo(&self, owner: &str, repo: &str) -> bool {
        owner.eq_ignore_ascii_case(self.place.owner) && repo.eq_ignore_ascii_case(self.place.repo)
    }

    fn known(&self, owner: &str, repo: &str) -> bool {
        self.same_repo(owner, repo) || self.lookup.repository(owner, repo)
    }

    fn current(&self, owner: &str, repo: &str) -> (String, String) {
        self.lookup
            .renamed(owner, repo)
            .unwrap_or_else(|| (owner.to_owned(), repo.to_owned()))
    }

    fn reference(&self, href: &str) -> Option<Reference> {
        let path = href.strip_prefix(self.place.web)?.strip_prefix('/')?;
        let parts: Vec<&str> = path.split('/').collect();
        let reference = self.written_reference(&parts)?;
        Some(match reference {
            Reference::Issue {
                owner,
                repo,
                number,
            } => {
                let (owner, repo) = self.current(&owner, &repo);
                Reference::Issue {
                    owner,
                    repo,
                    number,
                }
            }
            Reference::Commit { owner, repo, sha } => {
                let (owner, repo) = self.current(&owner, &repo);
                Reference::Commit { owner, repo, sha }
            }
            Reference::Compare { owner, repo, range } => {
                let (owner, repo) = self.current(&owner, &repo);
                Reference::Compare { owner, repo, range }
            }
            advisory @ Reference::Advisory(_) => advisory,
        })
    }

    fn written_reference(&self, parts: &[&str]) -> Option<Reference> {
        match parts {
            [owner, repo, "issues" | "pull", number] => Some(Reference::Issue {
                owner: (*owner).to_owned(),
                repo: (*repo).to_owned(),
                number: number.parse().ok().filter(|n| *n > 0)?,
            }),
            [owner, repo, "commit", sha] if sha.len() == 40 && hex(sha) => {
                Some(Reference::Commit {
                    owner: (*owner).to_owned(),
                    repo: (*repo).to_owned(),
                    sha: (*sha).to_owned(),
                })
            }
            [owner, repo, "security", "advisories", id]
                if advisory_id(id) && self.same_repo(owner, repo) =>
            {
                Some(Reference::Advisory((*id).to_owned()))
            }
            [owner, repo, "compare", range @ ..] => {
                let range = range.join("/");
                (range.contains("...") && !range.contains('@')).then(|| Reference::Compare {
                    owner: (*owner).to_owned(),
                    repo: (*repo).to_owned(),
                    range,
                })
            }
            _ => None,
        }
    }

    fn qualifier(&self, owner: &str, repo: &str, separator: char) -> String {
        if self.same_repo(owner, repo) {
            String::new()
        } else if separator == '#' && self.lookup.same_network(owner, repo) {
            format!("{owner}#")
        } else {
            format!("{owner}/{repo}{separator}")
        }
    }

    fn issue_link(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        children: Vec<Node>,
    ) -> Option<Node> {
        let found = self.lookup.issue(owner, repo, number)?;
        let web = self.place.web;
        let (kind, path) = if found.pull {
            ("pull_request", "pull")
        } else {
            ("issue", "issues")
        };
        Some(element(
            "a",
            &[
                ("class", "issue-link js-issue-link"),
                ("data-error-text", "Failed to load title"),
                ("data-id", &found.id.to_string()),
                ("data-permission-text", "Title is private"),
                ("data-url", &format!("{web}/{owner}/{repo}/issues/{number}")),
                ("data-hovercard-type", kind),
                (
                    "data-hovercard-url",
                    &format!("/{owner}/{repo}/{path}/{number}/hovercard"),
                ),
                ("href", &format!("{web}/{owner}/{repo}/{path}/{number}")),
            ],
            children,
        ))
    }

    fn issue_text(&self, owner: &str, repo: &str, number: i64) -> Option<Node> {
        if self.lookup.issue(owner, repo, number).is_none() {
            let (owner, repo) = self.lookup.issue_home(owner, repo)?;
            return self.issue_text_in(&owner, &repo, number);
        }
        self.issue_text_in(owner, repo, number)
    }

    fn issue_text_in(&self, owner: &str, repo: &str, number: i64) -> Option<Node> {
        let qualifier = self.qualifier(owner, repo, '#');
        let text = if qualifier.is_empty() {
            format!("#{number}")
        } else {
            format!("{qualifier}{number}")
        };
        self.issue_link(owner, repo, number, vec![Node::Text(text)])
    }

    fn commit_link(&self, owner: &str, repo: &str, sha: &str) -> Node {
        let url = format!("{}/{owner}/{repo}/commit/{sha}", self.place.web);
        let mut children = Vec::new();
        let qualifier = self.qualifier(owner, repo, '@');
        if !qualifier.is_empty() {
            children.push(Node::Text(qualifier));
        }
        children.push(element("tt", &[], vec![Node::Text(sha[..7].to_owned())]));
        element(
            "a",
            &[
                ("class", "commit-link"),
                ("data-hovercard-type", "commit"),
                ("data-hovercard-url", &format!("{url}/hovercard")),
                ("href", &url),
            ],
            children,
        )
    }

    fn compare_link(&self, owner: &str, repo: &str, range: &str, href: &str) -> Node {
        let mut children = Vec::new();
        let qualifier = self.qualifier(owner, repo, '@');
        if !qualifier.is_empty() {
            children.push(Node::Text(qualifier));
        }
        let short = |side: &str| -> String {
            if (7..=40).contains(&side.len()) && hex(side) {
                side[..7].to_owned()
            } else {
                side.to_owned()
            }
        };
        let text = match range.split_once("...") {
            Some((base, head)) => format!("{}...{}", short(base), short(head)),
            None => range.to_owned(),
        };
        children.push(element("tt", &[], vec![Node::Text(text)]));
        element("a", &[("class", "commit-link"), ("href", href)], children)
    }

    fn mention(&self, login: &str, text: Vec<Node>) -> Option<Node> {
        let found = self.lookup.account(login)?;
        let (kind, hovercard) = if found.organization {
            ("organization", format!("/orgs/{login}/hovercard"))
        } else {
            ("user", format!("/users/{login}/hovercard"))
        };
        Some(element(
            "a",
            &[
                ("class", "user-mention notranslate"),
                ("data-hovercard-type", kind),
                ("data-hovercard-url", &hovercard),
                ("data-octo-click", "hovercard-link-click"),
                ("data-octo-dimensions", "link_type:self"),
                ("href", &format!("{}/{login}", self.place.web)),
            ],
            text,
        ))
    }

    fn anchor(&self, mut a: Element) -> Node {
        let Some(href) = a.attr("href").map(str::to_owned) else {
            return Node::Element(a);
        };
        let autolink = matches!(a.children.as_slice(), [Node::Text(t)] if *t == href);
        match self.reference(&href) {
            Some(Reference::Issue {
                owner,
                repo,
                number,
            }) => {
                if autolink {
                    if let Some(link) = self.issue_text(&owner, &repo, number) {
                        return link;
                    }
                } else if let Some(found) = self.lookup.issue(&owner, &repo, number) {
                    let (kind, path) = if found.pull {
                        ("pull_request", "pull")
                    } else {
                        ("issue", "issues")
                    };
                    a.attrs
                        .push(("data-hovercard-type".to_owned(), kind.to_owned()));
                    a.attrs.push((
                        "data-hovercard-url".to_owned(),
                        format!("/{owner}/{repo}/{path}/{number}/hovercard"),
                    ));
                }
                Node::Element(a)
            }
            Some(Reference::Commit { owner, repo, sha })
                if autolink && self.known(&owner, &repo) =>
            {
                self.commit_link(&owner, &repo, &sha)
            }
            Some(Reference::Compare { owner, repo, range })
                if autolink && self.known(&owner, &repo) =>
            {
                let href = format!("{}/{owner}/{repo}/compare/{range}", self.place.web);
                self.compare_link(&owner, &repo, &range, &href)
            }
            Some(Reference::Advisory(id)) if autolink => element(
                "a",
                &[("title", &id), ("href", &href)],
                vec![Node::Text(id.clone())],
            ),
            _ => {
                match scheme(&href).as_deref() {
                    Some("http" | "https")
                        if !href.starts_with(&format!("{}/", self.place.web))
                            && href != self.place.web =>
                    {
                        a.attrs.retain(|(k, _)| k != "rel");
                        a.attrs.push(("rel".to_owned(), "nofollow".to_owned()));
                    }
                    None if !href.starts_with(['/', '#']) && !href.is_empty() => {
                        let resolved = self.relative(&href);
                        if let Some(slot) = a.attrs.iter_mut().find(|(k, _)| k == "href") {
                            slot.1 = resolved;
                        }
                    }
                    _ => {}
                }
                Node::Element(a)
            }
        }
    }

    fn relative(&self, href: &str) -> String {
        let place = self.place;
        let (path, tail) = href.split_at(href.find(['?', '#']).unwrap_or(href.len()));
        let mut segments: Vec<&str> = vec![place.owner, place.repo, "blob"];
        segments.extend(place.tag.split('/'));
        let parts: Vec<&str> = path.split('/').collect();
        for part in &parts {
            match *part {
                "." => {}
                ".." => {
                    segments.pop();
                }
                part => segments.push(part),
            }
        }
        if parts.last().is_some_and(|p| matches!(*p, "." | "..")) {
            segments.push("");
        }
        format!("/{}{tail}", segments.join("/"))
    }

    fn own_image(&self, src: &str) -> bool {
        if scheme(src).is_none() {
            return true;
        }
        let src = src.to_ascii_lowercase();
        let rest = src.split_once("//").map_or("", |(_, rest)| rest);
        let rest = rest.split(['?', '#']).next().unwrap_or_default();
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = authority.rsplit('@').next().unwrap_or_default();
        let host = host.split(':').next().unwrap_or_default();
        host == "github.com"
            || host.ends_with(".githubusercontent.com")
            || path.contains(&self.place.repo.to_ascii_lowercase())
    }

    fn image(&self, mut img: Element, in_link: bool) -> Option<Node> {
        let src = img.attr("src").unwrap_or_default().to_owned();
        if !src.is_empty() && self.own_image(&src) {
            return None;
        }
        img.attrs
            .push(("style".to_owned(), "max-width: 100%;".to_owned()));
        if in_link || src.is_empty() {
            return Some(Node::Element(img));
        }
        Some(element(
            "a",
            &[
                ("target", "_blank"),
                ("rel", "noopener noreferrer nofollow"),
                ("href", &src),
            ],
            vec![Node::Element(img)],
        ))
    }

    fn code_block(pre: &Element) -> Option<Node> {
        let [Node::Element(code)] = pre.children.as_slice() else {
            return None;
        };
        if code.name != "code" {
            return None;
        }
        let text = code.text();
        let copy = text.strip_suffix('\n').unwrap_or(&text).to_owned();
        let lang = pre.attr("lang");
        if let Some(scope) = lang.and_then(scope) {
            let class = format!(
                "highlight highlight-{}{HIGHLIGHT_TAIL}",
                scope.replace('.', "-")
            );
            return Some(element(
                "div",
                &[
                    ("class", &class),
                    ("data-snippet-clipboard-copy-content", &copy),
                ],
                vec![element("pre", &[], vec![Node::Text(copy.clone())])],
            ));
        }
        let pre_attrs: &[(&str, &str)] = match lang {
            Some(lang) => &[("lang", lang), ("class", "notranslate")],
            None => &[("class", "notranslate")],
        };
        Some(element(
            "div",
            &[
                ("class", SNIPPET),
                ("data-snippet-clipboard-copy-content", &copy),
            ],
            vec![element(
                "pre",
                pre_attrs,
                vec![element("code", &[], vec![Node::Text(text)])],
            )],
        ))
    }

    fn nodes(&self, nodes: &mut Vec<Node>, skip_text: bool, in_link: bool) {
        let mut out = Vec::with_capacity(nodes.len());
        for node in std::mem::take(nodes) {
            match node {
                Node::Text(t) if !skip_text => self.text(&t, &mut out),
                node @ (Node::Text(_) | Node::Comment) => out.push(node),
                Node::Element(mut e) => {
                    if e.name == "pre"
                        && let Some(block) = Self::code_block(&e)
                    {
                        out.push(block);
                        continue;
                    }
                    let skip = skip_text || SKIPPED_PARENTS.contains(&e.name.as_str());
                    let link = in_link || e.name == "a";
                    self.nodes(&mut e.children, skip, link);
                    let node = match e.name.as_str() {
                        "a" if e.children.is_empty() => None,
                        "a" => Some(self.anchor(e)),
                        "img" => self.image(e, in_link),
                        "blockquote" => Some(alert(e)),
                        _ => Some(Node::Element(e)),
                    };
                    out.extend(node);
                }
            }
        }
        merge_text(&mut out);
        *nodes = out;
    }

    fn text(&self, text: &str, out: &mut Vec<Node>) {
        let mut plain = 0;
        let mut at = 0;
        while at < text.len() {
            let before = text[..at].chars().next_back();
            let boundary = before.is_none_or(|c| !word(c));
            let found = if boundary {
                self.reference_at(&text[at..], before)
            } else {
                None
            };
            if let Some((len, node)) = found {
                if plain < at {
                    out.push(Node::Text(text[plain..at].to_owned()));
                }
                out.push(node);
                at += len;
                plain = at;
            } else {
                at += text[at..].chars().next().map_or(1, char::len_utf8);
            }
        }
        if plain < text.len() {
            out.push(Node::Text(text[plain..].to_owned()));
        }
    }

    fn reference_at(&self, s: &str, before: Option<char>) -> Option<(usize, Node)> {
        if let Some(rest) = s.strip_prefix('@') {
            let len = login_len(rest);
            let after = &rest[len..];
            let fits = len > 0
                && match after.chars().next() {
                    None => true,
                    Some('/') => false,
                    Some('.') => after.strip_prefix('.').is_some_and(ends_word),
                    Some(c) => !word(c) && c != '-',
                };
            if fits {
                let login = &rest[..len];
                let node = self.mention(login, vec![Node::Text(format!("@{login}"))])?;
                return Some((len + 1, node));
            }
            return None;
        }
        if let Some(rest) = s.strip_prefix('#') {
            let len = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            if len == 0 || !ends_word(&rest[len..]) {
                return None;
            }
            let number = rest[..len].parse().ok()?;
            let node = self.issue_text(self.place.owner, self.place.repo, number)?;
            return Some((len + 1, node));
        }
        let Some(name) = run(s, LOGIN_MAX, name_char) else {
            return self.bare_commit(s, before);
        };
        if name == 0 {
            return None;
        }
        let (owner, repo, rest) = match s[name..].strip_prefix('/') {
            Some(after) => {
                let Some(len) = run(after, REPO_MAX, name_char) else {
                    return self.bare_commit(s, before);
                };
                (&s[..name], &after[..len], &after[len..])
            }
            None => (&s[..name], "", &s[name..]),
        };
        if let Some(digits) = rest.strip_prefix('#') {
            let len = digits
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(digits.len());
            if len == 0 || !ends_word(&digits[len..]) || repo.is_empty() {
                return None;
            }
            let number = digits[..len].parse().ok()?;
            let (owner, repo) = self.current(owner, repo);
            let node = self.issue_text(&owner, &repo, number)?;
            return Some((s.len() - digits.len() + len, node));
        }
        if let Some(sha) = rest.strip_prefix('@') {
            let len = sha
                .find(|c: char| !c.is_ascii_hexdigit())
                .unwrap_or(sha.len());
            let repo = if repo.is_empty() {
                self.place.repo
            } else {
                repo
            };
            if !(7..=40).contains(&len) || !ends_word(&sha[len..]) || !hex(&sha[..len]) {
                return None;
            }
            let (owner, repo) = self.current(owner, repo);
            let full = self.lookup.commit(&owner, &repo, &sha[..len])?;
            return Some((
                s.len() - sha.len() + len,
                self.commit_link(&owner, &repo, &full),
            ));
        }
        self.bare_commit(s, before)
    }

    fn bare_commit(&self, s: &str, before: Option<char>) -> Option<(usize, Node)> {
        let len = s.find(|c: char| !c.is_ascii_hexdigit()).unwrap_or(s.len());
        let opens = before.is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{'));
        if !opens || !(7..=40).contains(&len) || !hex(&s[..len]) || !ends_word(&s[len..]) {
            return None;
        }
        let (owner, repo) = (self.place.owner, self.place.repo);
        let full = self.lookup.commit(owner, repo, &s[..len])?;
        Some((len, self.commit_link(owner, repo, &full)))
    }
}

/// Links what GitHub links in rendered Markdown at `place`: wraps code blocks and images, marks
/// links to other hosts `nofollow`, resolves relative links against the release tag, and turns
/// mentions, issue and pull request references, commits and comparisons into GitHub's links when
/// `lookup` finds them.
pub(super) fn link(nodes: &mut Vec<Node>, place: &Place<'_>, lookup: &impl Lookup) {
    Linker { place, lookup }.nodes(nodes, false, false);
}
