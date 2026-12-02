use std::borrow::Cow;
use std::sync::LazyLock;

use fancy_regex::Regex;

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
const MAX_NAME_BYTES: usize = 255;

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

/// The patterns of licensee's `LicenseFile::FILENAME_REGEXES` with their scores in percent, in
/// its order: the first that matches a name gives its score.
static FILE_NAMES: LazyLock<Vec<(Regex, u32)>> = LazyLock::new(|| {
    const LICENSE: &str = "(un)?licen[sc]e";
    const COPYING: &str = "copying";
    const COPYRIGHT: &str = "copyright";
    const PREFERRED: &str = r"(?-i:\.(md|markdown|txt|html))";
    const LICENSE_EXT: &str = r"\.(?!spdx|header)([^./]|\.[0-9])+";
    const OTHER_EXT: &str = r"\.(?!xml|sh|go|gemspec)([^./]|\.[0-9])+";
    const ANY_EXT: &str = r"\.([^./]|\.[0-9])+";
    [
        (format!(r"\A{LICENSE}\z"), 100),
        (format!(r"\A{LICENSE}{PREFERRED}\z"), 95),
        (format!(r"\A{COPYING}\z"), 90),
        (format!(r"\A{COPYING}{PREFERRED}\z"), 85),
        (format!(r"\A{LICENSE}{LICENSE_EXT}\z"), 80),
        (format!(r"\A{COPYING}{ANY_EXT}\z"), 75),
        (format!(r"\A{LICENSE}[-_][^.]*({OTHER_EXT})?\z"), 70),
        (format!(r"\A{COPYING}[-_][^.]*({OTHER_EXT})?\z"), 65),
        (
            format!(r"\A[0-9A-Za-z_]+[-_]{LICENSE}[^.]*({OTHER_EXT})?\z"),
            60,
        ),
        (
            format!(r"\A[0-9A-Za-z_]+[-_]{COPYING}[^.]*({OTHER_EXT})?\z"),
            55,
        ),
        (format!(r"\Aofl{PREFERRED}\z"), 50),
        (format!(r"\Aofl{OTHER_EXT}\z"), 45),
        (r"\Aofl\z".to_owned(), 40),
        (format!(r"\A{COPYRIGHT}\z"), 35),
        (format!(r"\A{COPYRIGHT}{PREFERRED}\z"), 30),
        (format!(r"\A{COPYRIGHT}{OTHER_EXT}\z"), 25),
        (format!(r"\A{COPYRIGHT}[-_][^.]*({OTHER_EXT})?\z"), 20),
        (r"\Apatents\z".to_owned(), 15),
        (format!(r"\Apatents{OTHER_EXT}\z"), 10),
    ]
    .into_iter()
    .filter_map(|(pattern, score)| Some((Regex::new(&format!("(?i){pattern}")).ok()?, score)))
    .collect()
});

/// How well `name` fits a license file, from 0 for no fit to 100 for `LICENSE`, by the
/// file name patterns of GitHub's licensee.
pub(crate) fn file_score(name: &str) -> u32 {
    if name.len() > MAX_NAME_BYTES {
        return 0;
    }
    FILE_NAMES
        .iter()
        .find(|(pattern, _)| pattern.is_match(name).unwrap_or(false))
        .map_or(0, |(_, score)| *score)
}
