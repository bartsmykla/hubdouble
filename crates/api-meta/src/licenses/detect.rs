use std::borrow::Cow;
use std::sync::LazyLock;

use super::{LICENSES, License};

const END_OF_TERMS: &str = "end of terms and conditions";
const NOTICES: [&str; 5] = [
    "copyright",
    "(c)",
    "©",
    "all rights reserved",
    "portions copyright",
];
const OPTIONAL: [(&str, &str); 4] = [
    ("creative commons legal code", "legal code"),
    ("cc0 1.0 universal", "universal"),
    (
        "creative commons corporation is not a law firm",
        "hereunder.",
    ),
    ("for more information, please see", "\n"),
];
const TITLE_WORDS: usize = 10;
const LENGTH_TOLERANCE: usize = 50;
pub(crate) const MAX_LICENSE_BYTES: usize = 128 * 1024;
const SIMILAR_PER_MILLE: usize = 980;
const PREFERRED_EXTENSIONS: [&str; 4] = ["md", "markdown", "txt", "html"];
const UNSCORED_EXTENSIONS: [&str; 3] = ["spdx", "header", "gemspec"];
const LICENSE: [&str; 4] = ["unlicense", "unlicence", "license", "licence"];
const COPYING: [&str; 2] = ["copying", "copyright"];

struct Normalized {
    words: Vec<Box<str>>,
    length: usize,
}

static KNOWN: LazyLock<Vec<Normalized>> =
    LazyLock::new(|| LICENSES.iter().map(|l| normalize(l.body)).collect());

fn is_title(line: &str) -> bool {
    line.split_whitespace().count() <= TITLE_WORDS
        && ["license", "licence"].iter().any(|w| line.contains(w))
}

fn is_notice(line: &str) -> bool {
    let line = line.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '(' && c != '©');
    NOTICES.iter().any(|notice| line.starts_with(notice))
}

fn without_list_marker(line: &str) -> &str {
    let line = line.trim();
    let Some((marker, rest)) = line.split_once(char::is_whitespace) else {
        return line;
    };
    let numbered = || {
        let inner = marker.strip_prefix('(').unwrap_or(marker);
        inner
            .strip_suffix(['.', ')'])
            .is_some_and(|n| (1..=2).contains(&n.len()) && n.chars().all(char::is_alphanumeric))
    };
    if matches!(marker, "*" | "-" | "+" | "•") || numbered() {
        rest.trim_start()
    } else {
        line
    }
}

fn without_optional(text: &str) -> Cow<'_, str> {
    let mut text = Cow::Borrowed(text);
    for (from, to) in OPTIONAL {
        let found = text.find(from).and_then(|start| {
            let end = text[start..].find(to)? + start + to.len();
            Some((start, end))
        });
        if let Some((start, end)) = found {
            text.to_mut().replace_range(start..end, "");
        }
    }
    text
}

fn normalize(text: &str) -> Normalized {
    let lower = text.to_lowercase();
    let terms = lower
        .find(END_OF_TERMS)
        .map_or(lower.as_str(), |at| &lower[..at + END_OF_TERMS.len()]);
    let terms = without_optional(terms);
    let mut lines = terms
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .peekable();
    lines.next_if(|line| is_title(line));
    while lines.next_if(|line| is_notice(line)).is_some() {}
    let mut words: Vec<Box<str>> = Vec::new();
    let mut length = 0;
    for line in lines {
        for word in without_list_marker(line)
            .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '/' | '-')))
            .map(|w| w.trim_matches(['/', '-']))
            .filter(|w| !w.is_empty())
        {
            length += word.len() + 1;
            words.push(word.into());
        }
    }
    words.sort_unstable();
    words.dedup();
    Normalized { words, length }
}

fn shared(a: &[Box<str>], b: &[Box<str>]) -> usize {
    let (mut at, mut count) = (0, 0);
    for word in a {
        while b.get(at).is_some_and(|other| other < word) {
            at += 1;
        }
        if b.get(at) == Some(word) {
            count += 1;
        }
    }
    count
}

fn similarity(file: &Normalized, known: &Normalized) -> Option<usize> {
    let delta = file.length.abs_diff(known.length);
    if delta > known.length / LENGTH_TOLERANCE {
        return None;
    }
    let total = file.words.len() + known.words.len();
    (total > 0).then(|| 2000 * shared(&file.words, &known.words) / total)
}

/// The known license whose text `text` is, by the word comparison that `docs/fidelity.md`
/// describes, or none.
pub(crate) fn license_of(text: &str) -> Option<&'static License> {
    if text.len() > MAX_LICENSE_BYTES {
        return None;
    }
    let file = normalize(text);
    KNOWN
        .iter()
        .zip(LICENSES.iter())
        .filter_map(|(known, license)| Some((similarity(&file, known)?, license)))
        .filter(|(similar, _)| *similar >= SIMILAR_PER_MILLE)
        .max_by_key(|(similar, _)| *similar)
        .map(|(_, license)| license)
}

fn after<'a>(stem: &'a str, words: &[&str]) -> Option<&'a str> {
    words.iter().find_map(|word| stem.strip_prefix(word))
}

fn stem_score(stem: &str) -> Option<(u32, bool)> {
    for (words, exact, suffixed) in [(&LICENSE[..], 100, 70), (&COPYING[..], 90, 65)] {
        match after(stem, words) {
            Some("") => return Some((exact, true)),
            Some(rest) if rest.starts_with(['-', '_']) => return Some((suffixed, false)),
            _ => {}
        }
    }
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let words = stem.find(|c: char| !word(c)).unwrap_or(stem.len());
    let named = |kinds: &[&str]| {
        stem.match_indices(['-', '_'])
            .any(|(at, _)| at > 0 && at <= words && after(&stem[at + 1..], kinds).is_some())
    };
    if named(&LICENSE) {
        Some((60, false))
    } else if named(&COPYING) {
        Some((55, false))
    } else {
        None
    }
}

/// How well `name` fits a license file, from 0 for no fit to 100 for `LICENSE`, in the order
/// in which GitHub's licensee prefers file names.
pub(crate) fn file_score(name: &str) -> u32 {
    let lower = name.to_ascii_lowercase();
    let (stem, extension) = match lower.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            (stem, Some(extension))
        }
        Some(_) => return 0,
        None => (lower.as_str(), None),
    };
    if stem.contains('.') || extension.is_some_and(|e| UNSCORED_EXTENSIONS.contains(&e)) {
        return 0;
    }
    let preferred = extension.is_some_and(|e| PREFERRED_EXTENSIONS.contains(&e));
    match (stem, extension) {
        ("ofl", None) => 40,
        ("ofl", Some(_)) if preferred => 50,
        ("ofl", Some(_)) => 45,
        ("patents", None) => 35,
        ("patents", Some(_)) => 30,
        _ => match (stem_score(stem), extension) {
            (None, _) => 0,
            (Some((score, _)), None) | (Some((score, false)), Some(_)) => score,
            (Some((score, true)), Some(_)) if preferred => score - 5,
            (Some((score, true)), Some(_)) => score - 20 + u32::from(score == 90) * 5,
        },
    }
}
