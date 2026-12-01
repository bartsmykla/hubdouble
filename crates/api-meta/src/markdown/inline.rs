use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::LazyLock;

use super::{Referenced, Settings, html};

const IMAGES: &str = "https://github.githubassets.com/images/icons/emoji/";
const MAX_DOMAIN_BYTES: usize = 255;
const TRAILING: [char; 10] = ['?', '!', '.', ',', ':', '*', '_', '~', '\'', '"'];

static CHARACTERS: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../data/emoji_characters.json")).unwrap_or_default()
});

static PICTURES: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    let all: HashMap<String, String> =
        serde_json::from_str(include_str!("../../data/emojis.json")).unwrap_or_default();
    all.into_iter()
        .filter_map(|(name, url)| {
            let file = url.strip_prefix(IMAGES)?.split('?').next()?;
            (!file.contains('/')).then(|| (name, file.to_owned()))
        })
        .collect()
});

fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn before(text: &str, at: usize) -> Option<char> {
    text[..at].chars().next_back()
}

/// The place after the last character of `text` that `stops` takes, or the start.
fn after_last(text: &str, stops: impl Fn(char) -> bool) -> usize {
    text.char_indices()
        .rev()
        .find(|(_, c)| stops(*c))
        .map_or(0, |(at, c)| at + c.len_utf8())
}

struct Found {
    start: usize,
    end: usize,
    html: String,
}

fn domain_end(text: &str, dotted: bool) -> Option<usize> {
    let named = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.');
    let mut end = text.len();
    for (at, c) in text.char_indices() {
        if !named(c) {
            end = at;
            break;
        }
        if at >= MAX_DOMAIN_BYTES {
            return None;
        }
    }
    let domain = text[..end].trim_end_matches('.');
    let valid = !domain.is_empty()
        && domain.split('.').all(|part| !part.is_empty())
        && (!dotted || domain.contains('.'));
    valid.then_some(end)
}

fn url_end(text: &str, domain: usize) -> usize {
    let mut end = text[domain..]
        .find(|c: char| c.is_whitespace() || c == '<')
        .map_or(text.len(), |e| e + domain);
    let mut closing = text[..end].matches(')').count();
    let opening = text[..end].matches('(').count();
    loop {
        let link = &text[..end];
        let Some(last) = link.chars().next_back() else {
            return end;
        };
        if TRAILING.contains(&last) {
            end -= last.len_utf8();
        } else if last == ')' && closing > opening {
            closing -= 1;
            end -= 1;
        } else if last == ';' {
            let name_start = after_last(&link[..end - 1], |c| !c.is_alphanumeric());
            if name_start == end - 1 || !link[..name_start].ends_with('&') {
                return end;
            }
            end = name_start - 1;
        } else {
            return end;
        }
    }
}

fn anchor(target: &str, shown: &str, settings: &Settings<'_>) -> String {
    let mut out = String::from("<a href=\"");
    html::href(&mut out, target);
    out.push('"');
    if html::foreign(target, settings) {
        out.push_str(" rel=\"nofollow\"");
    }
    out.push('>');
    html::text(&mut out, shown);
    out.push_str("</a>");
    out
}

fn web_link(text: &str, at: usize, settings: &Settings<'_>) -> Option<Found> {
    let rest = &text[at..];
    let starts = |prefix: &str| html::after_prefix(rest, prefix).is_some();
    let (scheme, prefix) = if starts("https://") {
        (8, "")
    } else if starts("http://") {
        (7, "")
    } else if starts("www.") {
        (0, "http://")
    } else {
        return None;
    };
    let previous = before(text, at);
    let placed = if scheme == 0 {
        previous.is_none_or(|c| c.is_whitespace() || matches!(c, '*' | '_' | '~' | '('))
    } else {
        previous.is_none_or(|c| !c.is_alphanumeric())
    };
    if !placed {
        return None;
    }
    let domain = domain_end(&rest[scheme..], scheme == 0)? + scheme;
    let end = url_end(rest, domain);
    if end <= scheme {
        return None;
    }
    let shown = &rest[..end];
    Some(Found {
        start: at,
        end: at + end,
        html: anchor(&format!("{prefix}{shown}"), shown, settings),
    })
}

fn email(text: &str, at_sign: usize, floor: usize) -> Option<Found> {
    let local = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-');
    let start = floor + after_last(&text[floor..at_sign], |c| !local(c));
    if start == at_sign {
        return None;
    }
    let rest = &text[at_sign + 1..];
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
        .unwrap_or(rest.len());
    let domain = rest[..end].trim_end_matches('.');
    if !domain.contains('.') || domain.split('.').any(str::is_empty) || domain.ends_with(['-', '_'])
    {
        return None;
    }
    let mut start = start;
    let mut target = String::new();
    for scheme in ["mailto:", "xmpp:"] {
        if text[floor..start].ends_with(scheme) {
            start -= scheme.len();
        }
    }
    let shown = &text[start..at_sign + 1 + domain.len()];
    if !shown.contains(':') {
        target.push_str("mailto:");
    }
    target.push_str(shown);
    let mut html = String::from("<a href=\"");
    html::href(&mut html, &target);
    html.push_str("\">");
    html::text(&mut html, shown);
    html.push_str("</a>");
    Some(Found {
        start,
        end: start + shown.len(),
        html,
    })
}

fn mention(text: &str, at: usize, settings: &Settings<'_>) -> Option<Found> {
    if before(text, at).is_some_and(word) {
        return None;
    }
    let rest = &text[at + 1..];
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(rest.len());
    let login = &rest[..end];
    let after = &rest[end..];
    let dots = after.trim_start_matches('.');
    let ends = match after.chars().next() {
        None => true,
        Some('/') => false,
        Some('.') => dots.chars().next().is_none_or(|c| !word(c)),
        Some(c) => !word(c),
    };
    if login.is_empty() || login.starts_with('-') || !ends {
        return None;
    }
    let found = settings.lookup.account(login)?;
    let (kind, path) = if found.organization {
        ("organization", "orgs")
    } else {
        ("user", "users")
    };
    let login = &found.login;
    let mut html = String::new();
    let _ = write!(
        html,
        "<a class=\"user-mention notranslate\" data-hovercard-type=\"{kind}\" \
         data-hovercard-url=\"/{path}/{login}/hovercard\" \
         data-octo-click=\"hovercard-link-click\" data-octo-dimensions=\"link_type:self\" \
         href=\"{}/{login}\">@{login}</a>",
        settings.web
    );
    Some(Found {
        start: at,
        end: at + 1 + end,
        html,
    })
}

fn issue_link(found: &Referenced, shown: &str, settings: &Settings<'_>) -> String {
    let Referenced {
        id,
        pull,
        owner,
        repo,
        number,
        ..
    } = found;
    let (kind, path) = if *pull {
        ("pull_request", "pull")
    } else {
        ("issue", "issues")
    };
    let web = settings.web;
    format!(
        "<a class=\"issue-link js-issue-link\" data-error-text=\"Failed to load title\" \
         data-id=\"{id}\" data-permission-text=\"Title is private\" \
         data-url=\"{web}/{owner}/{repo}/issues/{number}\" data-hovercard-type=\"{kind}\" \
         data-hovercard-url=\"/{owner}/{repo}/{path}/{number}/hovercard\" \
         href=\"{web}/{owner}/{repo}/{path}/{number}\">{shown}</a>"
    )
}

fn number(text: &str) -> Option<(i64, usize)> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if text[end..].chars().next().is_some_and(word) {
        return None;
    }
    Some((text[..end].parse().ok()?, end))
}

fn reference(text: &str, hash: usize, floor: usize, settings: &Settings<'_>) -> Option<Found> {
    let (number, digits) = number(&text[hash + 1..])?;
    let end = hash + 1 + digits;
    let named = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/');
    let start = floor + after_last(&text[floor..hash], |c| !named(c));
    let name = &text[start..hash];
    if let Some((owner, repo)) = name.split_once('/') {
        if owner.is_empty() || repo.is_empty() || repo.contains('/') {
            return None;
        }
        let found = settings.lookup.issue(Some((owner, repo)), number)?;
        let shown = if found.in_context {
            format!("#{number}")
        } else {
            format!("{}/{}#{number}", found.owner, found.repo)
        };
        return Some(Found {
            start,
            end,
            html: issue_link(&found, &shown, settings),
        });
    }
    if !name.is_empty() {
        return None;
    }
    let found = settings.lookup.issue(None, number)?;
    Some(Found {
        start: hash,
        end,
        html: issue_link(&found, &text[hash..end], settings),
    })
}

fn short_reference(text: &str, at: usize, settings: &Settings<'_>) -> Option<Found> {
    if before(text, at).is_some_and(word) {
        return None;
    }
    let (number, digits) = number(&text[at + 3..])?;
    let end = at + 3 + digits;
    let found = settings.lookup.issue(None, number)?;
    Some(Found {
        start: at,
        end,
        html: issue_link(&found, &text[at..end], settings),
    })
}

fn next(text: &str, from: usize, settings: &Settings<'_>, addresses: bool) -> Option<Found> {
    let mut at = from;
    while let Some(offset) = text[at..].find(['h', 'H', 'w', 'W', '@', '#', 'g', 'G']) {
        at += offset;
        let found = match text.as_bytes()[at] {
            b'@' => addresses
                .then(|| email(text, at, from))
                .flatten()
                .or_else(|| settings.gfm.then(|| mention(text, at, settings)).flatten()),
            b'#' if settings.gfm => reference(text, at, from, settings),
            b'g' | b'G'
                if settings.gfm
                    && text[at..]
                        .get(..3)
                        .is_some_and(|g| g.eq_ignore_ascii_case("gh-")) =>
            {
                short_reference(text, at, settings)
            }
            b'h' | b'H' | b'w' | b'W' if addresses => web_link(text, at, settings),
            _ => None,
        };
        if let Some(found) = found.filter(|f| f.start >= from) {
            return Some(found);
        }
        at += 1;
    }
    None
}

fn shortcode(text: &str, colon: usize) -> Option<(&str, usize)> {
    let rest = &text[colon + 1..];
    let end = rest.find(':')?;
    let name = &rest[..end];
    (CHARACTERS.contains_key(name) || PICTURES.contains_key(name))
        .then_some((name, colon + end + 2))
}

/// Appends `text` with its emoji names replaced, as live GitHub replaces them: only when
/// every name of the text follows its start, white space or another name.
fn emoji(out: &mut String, text: &str, references: bool) {
    let escaped = if references {
        html::text_with_references
    } else {
        html::text
    };
    let mut found: Vec<(usize, usize, &str)> = Vec::new();
    let mut at = 0;
    while let Some(offset) = text[at..].find(':') {
        let colon = at + offset;
        match shortcode(text, colon) {
            Some((name, end)) => {
                let follows = found.last().is_some_and(|(_, last, _)| *last == colon)
                    || before(text, colon).is_none_or(char::is_whitespace);
                if !follows {
                    escaped(out, text);
                    return;
                }
                found.push((colon, end, name));
                at = end;
            }
            None => at = colon + 1,
        }
    }
    let mut written = 0;
    for (start, end, name) in found {
        escaped(out, &text[written..start]);
        if let Some(character) = CHARACTERS.get(name) {
            out.push_str(character);
        } else if let Some(file) = PICTURES.get(name) {
            let _ = write!(
                out,
                "<img class=\"emoji\" title=\":{name}:\" alt=\":{name}:\" src=\"{IMAGES}{file}\" \
                 height=\"20\" width=\"20\" align=\"absmiddle\">"
            );
        }
        written = end;
    }
    escaped(out, &text[written..]);
}

/// Appends one text node: its bare addresses as links, in `gfm` mode its mentions and issue
/// references, and its emoji names. `linked` says whether a link holds the text, which then
/// keeps only the emoji.
pub(crate) fn text(out: &mut String, text: &str, settings: &Settings<'_>, linked: bool) {
    if linked {
        emoji(out, text, false);
        return;
    }
    filtered(out, text, settings, true, false);
}

/// Appends the text between the raw tags of an HTML block, where live GitHub links a bare
/// address only in the default mode.
pub(crate) fn between_tags(out: &mut String, text: &str, settings: &Settings<'_>) {
    filtered(out, text, settings, !settings.gfm, true);
}

fn filtered(
    out: &mut String,
    text: &str,
    settings: &Settings<'_>,
    addresses: bool,
    references: bool,
) {
    let mut written = 0;
    while let Some(found) = next(text, written, settings, addresses) {
        emoji(out, &text[written..found.start], references);
        out.push_str(&found.html);
        written = found.end;
    }
    emoji(out, &text[written..], references);
}
