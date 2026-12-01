use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::ops::Range;

use http::HeaderMap;
use http::header::ACCEPT;

const VENDOR: &str = "github";
const VERSIONS: [&str; 2] = ["v3", "v4"];

/// One media range of an `Accept` header as GitHub reads it, which is how Sinatra's
/// `request.accept` reads it.
#[derive(Debug, Clone, Copy)]
pub struct MediaRange<'a> {
    /// The range as matched, with its parameters and the whitespace after them.
    pub text: &'a str,
    /// The media type, `type/subtype`.
    pub media: &'a str,
    /// The value of the last `q` parameter as Ruby's `String#to_f` reads it, or 1 without one.
    pub q: f64,
    stars: usize,
    params: usize,
}

/// How an operation reads the `vnd.` of a GitHub range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vnd {
    /// `vnd.` in lower case only, as most operations read it.
    Lower,
    /// `vnd.` in any case, as the content read reads it.
    AnyCase,
}

impl Vnd {
    /// How the operation `operation_id` reads `vnd.`: in any case for `repos/get-content`, as
    /// live GitHub answered `application/VND.github.raw` there with the raw file and with `415`
    /// on a blob, commit or compare read.
    #[must_use]
    pub fn of(operation_id: &str) -> Self {
        if operation_id == "repos/get-content" {
            Vnd::AnyCase
        } else {
            Vnd::Lower
        }
    }

    fn starts(self, subtype: &str) -> Option<&str> {
        let (vnd, rest) = subtype.split_at_checked(4)?;
        let read = match self {
            Vnd::Lower => vnd == "vnd.",
            Vnd::AnyCase => vnd.eq_ignore_ascii_case("vnd."),
        };
        read.then_some(rest)
    }

    fn named_in(self, accept: &str) -> bool {
        match self {
            Vnd::Lower => accept.contains("vnd."),
            Vnd::AnyCase => accept
                .as_bytes()
                .windows(4)
                .any(|w| w.eq_ignore_ascii_case(b"vnd.")),
        }
    }
}

impl<'a> MediaRange<'a> {
    /// Whether the range is a GitHub media type, a subtype `vnd.github` under any type, with
    /// the type and `github` in any case and `vnd.` as `vnd` reads it, as GitHub reads it.
    #[must_use]
    pub fn is_github(self, vnd: Vnd) -> bool {
        Vendor::parse(self.media, vnd).is_some()
    }

    /// Whether the range is `application/json`, `application/*` or `text/*`, in any case.
    #[must_use]
    pub fn is_json(self) -> bool {
        ["application/json", "application/*", "text/*"]
            .iter()
            .any(|m| self.media.eq_ignore_ascii_case(m))
    }

    fn is_any(self) -> bool {
        self.media == "*/*"
    }

    fn serves_json(self, vnd: Vnd) -> bool {
        self.is_github(vnd) || self.is_json() || self.is_any()
    }

    fn vendor(self, vnd: Vnd) -> Option<Vendor<'a>> {
        Vendor::parse(self.media, vnd)
    }
}

/// The `Accept` header, with bytes outside ASCII read as text and bytes that are not UTF-8 as
/// U+FFFD, as GitHub reads a header with such bytes instead of ignoring it.
#[must_use]
pub fn accept_header(headers: &HeaderMap) -> Option<Cow<'_, str>> {
    headers
        .get(ACCEPT)
        .map(|value| String::from_utf8_lossy(value.as_bytes()))
}

/// The ranges of an `Accept` header in header order, as Sinatra finds them. A type is a word
/// or `*`, a `/`, then words and `*`, where one `.`, `-` or `+` may follow a word. A parameter
/// is `;`, a word with `.` before `=`, then a word with `.`, a quoted string or nothing. Text
/// that starts no range is skipped, and a range ends where the next character fits neither.
pub fn media_ranges(accept: &str) -> impl Iterator<Item = MediaRange<'_>> + Clone {
    let mut at = 0;
    std::iter::from_fn(move || {
        let (range, end) = range_from(accept, at)?;
        at = end;
        Some(range)
    })
}

/// The ranges of an `Accept` header in GitHub's order: the highest quality first, then the
/// fewest `*` in the type, then the most parameters other than `q`, then header order.
pub fn ranked(accept: &str) -> impl Iterator<Item = MediaRange<'_>> + Clone {
    let ranges = media_ranges(accept);
    let (plain, sorted) = if ranges.clone().is_sorted_by(|a, b| rank(a, b).is_le()) {
        (Some(ranges), None)
    } else {
        let mut all: Vec<MediaRange<'_>> = ranges.collect();
        all.sort_by(rank);
        (None, Some(all.into_iter()))
    };
    plain
        .into_iter()
        .flatten()
        .chain(sorted.into_iter().flatten())
}

/// The `X-GitHub-Media-Type` that GitHub answers to an `Accept` header, with `default` as the
/// version when no GitHub range names one. A first range in [`ranked`] order of `*/*`, or no
/// range, answers `github.{default}; format=json`. Otherwise the version is the first GitHub
/// range's, the names of every GitHub range join the param once each, and the format is the
/// one of the first range that GitHub serves when that range is a GitHub one. `unknown, `
/// comes first when the first range is not one GitHub serves, and `unknown` alone when none is.
/// `vnd` says how the operation reads the `vnd.` of a GitHub range.
#[must_use]
pub fn media_type(accept: Option<&str>, default: &str, vnd: Vnd) -> String {
    const PARAM: &str = "; param=";
    let accept = accept.unwrap_or("");
    let mut ranges = ranked(accept);
    let Some(first) = ranges.next() else {
        return if is_blank(accept) {
            format!("github.{default}; format=json")
        } else {
            "unknown".to_owned()
        };
    };
    if first.is_any() {
        return format!("github.{default}; format=json");
    }
    let mut out = String::new();
    let (mut served, mut format, mut names_at) = (false, None, None);
    let mut named: HashSet<&str> = HashSet::new();
    for range in std::iter::once(first).chain(ranges) {
        let vendor = range.vendor(vnd);
        if vendor.is_none() && !range.is_json() && !range.is_any() {
            if !served && out.is_empty() {
                out.push_str("unknown, ");
            }
            continue;
        }
        format = format.or(Some(vendor.and_then(|v| v.format)));
        served = true;
        let Some(vendor) = vendor else {
            continue;
        };
        let at = *names_at.get_or_insert_with(|| {
            let _ = write!(out, "github.{}{PARAM}", vendor.version.unwrap_or(default));
            out.len()
        });
        for name in vendor.names().filter(|&name| named.insert(name)) {
            if out.len() > at {
                out.push('.');
            }
            out.push_str(name);
        }
    }
    match names_at {
        None if !served => return "unknown".to_owned(),
        None => {
            let _ = write!(out, "github.{default}");
        }
        Some(at) if out.len() == at => out.truncate(at - PARAM.len()),
        Some(_) => {}
    }
    if let Some(f) = format.flatten() {
        let _ = write!(out, "; format={f}");
    }
    out
}

/// The ranges of an `Accept` header in [`ranked`] order when GitHub answers it with `415`:
/// it has a range, and none is a GitHub or JSON type, `*/*` or one of `served`. A header with
/// no media type in it, such as `foo`, gives its comma-separated parts as written. `vnd` says
/// how the operation reads the `vnd.` of a GitHub range.
#[must_use]
pub fn unsupported_ranges<'a>(accept: &'a str, served: &[&str], vnd: Vnd) -> Option<Vec<&'a str>> {
    if is_blank(accept)
        || media_ranges(accept)
            .any(|r| r.serves_json(vnd) || served.iter().any(|m| r.media.eq_ignore_ascii_case(m)))
    {
        return None;
    }
    let names: Vec<&str> = ranked(accept).map(|r| r.text).collect();
    if names.is_empty() {
        return Some(
            accept
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .collect(),
        );
    }
    Some(names)
}

/// The GitHub media type that an `Accept` header asks for, read from its GitHub ranges in
/// [`ranked`] order as GitHub reads them.
#[derive(Debug, Clone, Copy)]
pub struct GithubMedia<'a> {
    accept: &'a str,
    vnd: Vnd,
}

impl<'a> GithubMedia<'a> {
    /// The GitHub media type of `accept` for an operation that reads `vnd.` as `vnd` does, or
    /// `None` when no range is a GitHub one or the first range in [`ranked`] order is `*/*`,
    /// which GitHub answers with its default media type.
    #[must_use]
    pub fn of(accept: &'a str, vnd: Vnd) -> Option<Self> {
        if !vnd.named_in(accept) {
            return None;
        }
        let mut github = false;
        let first = media_ranges(accept)
            .inspect(|r| github |= r.is_github(vnd))
            .min_by(rank)?;
        (github && !first.is_any()).then_some(GithubMedia { accept, vnd })
    }

    /// The names after the version of each GitHub range in [`ranked`] order, a repeat
    /// included.
    pub fn params(self) -> impl Iterator<Item = &'a str> {
        ranked(self.accept)
            .filter_map(move |range| range.vendor(self.vnd))
            .flat_map(Vendor::names)
    }
}

#[derive(Clone, Copy)]
struct Vendor<'a> {
    version: Option<&'a str>,
    names: Option<&'a str>,
    format: Option<&'a str>,
}

impl<'a> Vendor<'a> {
    fn parse(media: &'a str, vnd: Vnd) -> Option<Self> {
        let (_, subtype) = media.split_once('/')?;
        let vendor = vnd.starts(subtype)?;
        if !vendor.get(..VENDOR.len())?.eq_ignore_ascii_case(VENDOR) {
            return None;
        }
        let rest = vendor.get(VENDOR.len()..)?;
        let (dotted, format) = match rest.split_once('+') {
            Some((dotted, format)) if !format.is_empty() => (dotted, Some(format)),
            _ => (rest, None),
        };
        let Some((_, names)) = dotted.split_once('.') else {
            return Some(Vendor {
                version: None,
                names: None,
                format,
            });
        };
        let (version, names) = match names.split_once('.') {
            Some((first, more)) if VERSIONS.contains(&first) => (Some(first), Some(more)),
            None if VERSIONS.contains(&names) => (Some(names), None),
            _ => (None, Some(names)),
        };
        Some(Vendor {
            version,
            names,
            format,
        })
    }

    fn names(self) -> impl Iterator<Item = &'a str> {
        self.names
            .into_iter()
            .flat_map(|names| names.split('.'))
            .filter(|name| !name.is_empty())
    }
}

struct Param {
    key: Range<usize>,
    value: Range<usize>,
    end: usize,
}

fn rank(a: &MediaRange<'_>, b: &MediaRange<'_>) -> Ordering {
    b.q.partial_cmp(&a.q)
        .unwrap_or(Ordering::Equal)
        .then(a.stars.cmp(&b.stars))
        .then(b.params.cmp(&a.params))
}

fn is_blank(accept: &str) -> bool {
    accept.split(',').all(|part| part.trim().is_empty())
}

fn range_from(accept: &str, from: usize) -> Option<(MediaRange<'_>, usize)> {
    let b = accept.as_bytes();
    let mut start = from;
    loop {
        let &first = b.get(start)?;
        let major = if is_word(first) {
            word_end(b, start)
        } else if first == b'*' {
            start + 1
        } else {
            start += 1;
            continue;
        };
        if b.get(major) != Some(&b'/') {
            start = if is_word(first) { major } else { start + 1 };
            continue;
        }
        let media_end = subtype_end(b, major + 1);
        let params_at = space_end(b, media_end);
        let (mut end, mut q, mut params) = (params_at, None, 0);
        for param in params_from(b, params_at) {
            end = param.end;
            if b.get(param.key) == Some(b"q".as_slice()) {
                q = Some(param.value);
            } else {
                params += 1;
            }
        }
        if params > 1 {
            params = distinct_keys(accept, params_at);
        }
        let media = accept.get(start..media_end)?;
        let range = MediaRange {
            text: accept.get(start..end)?,
            media,
            q: q.and_then(|value| accept.get(value)).map_or(1.0, quality),
            stars: media.bytes().filter(|&c| c == b'*').count(),
            params,
        };
        return Some((range, end));
    }
}

fn params_from(b: &[u8], from: usize) -> impl Iterator<Item = Param> {
    let mut at = from;
    std::iter::from_fn(move || {
        if b.get(at) != Some(&b';') {
            return None;
        }
        let param = param_at(b, at + 1)?;
        at = param.end;
        Some(param)
    })
}

fn param_at(b: &[u8], from: usize) -> Option<Param> {
    let key_at = space_end(b, from);
    let key_end = run_end(b, key_at, is_name);
    if key_end == key_at || b.get(key_end) != Some(&b'=') {
        return None;
    }
    let value_at = key_end + 1;
    let value_end = match b.get(value_at) {
        Some(&c) if is_name(c) => run_end(b, value_at, is_name),
        Some(b'"') => quoted_end(b, value_at).unwrap_or(value_at),
        _ => value_at,
    };
    Some(Param {
        key: key_at..key_end,
        value: value_at..value_end,
        end: space_end(b, value_end),
    })
}

fn distinct_keys(accept: &str, from: usize) -> usize {
    let mut keys: Vec<&str> = params_from(accept.as_bytes(), from)
        .filter_map(|param| accept.get(param.key))
        .filter(|&key| key != "q")
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys.len()
}

fn quoted_end(b: &[u8], open: usize) -> Option<usize> {
    let mut at = open + 1;
    loop {
        match b.get(at)? {
            b'"' => return Some(at + 1),
            b'\\' if matches!(b.get(at + 1), None | Some(b'\n')) => return None,
            b'\\' => at += 2,
            _ => at += 1,
        }
    }
}

fn subtype_end(b: &[u8], from: usize) -> usize {
    let mut at = from;
    loop {
        match b.get(at) {
            Some(&c) if is_word(c) => {
                at = word_end(b, at);
                if matches!(b.get(at), Some(b'.' | b'-' | b'+')) {
                    at += 1;
                }
            }
            Some(b'*') => at += 1,
            _ => return at,
        }
    }
}

fn quality(value: &str) -> f64 {
    let Some(quoted) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) else {
        return to_f(value);
    };
    if !quoted.contains('\\') {
        return to_f(quoted);
    }
    let mut plain = String::with_capacity(quoted.len());
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        plain.extend(if c == '\\' { chars.next() } else { Some(c) });
    }
    to_f(&plain)
}

fn to_f(text: &str) -> f64 {
    let text = text.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let b = text.as_bytes();
    let sign = usize::from(matches!(b.first(), Some(b'+' | b'-')));
    let mut end = digits_end(b, sign);
    let mut digits = end > sign;
    if b.get(end) == Some(&b'.') && b.get(end + 1).is_some_and(u8::is_ascii_digit) {
        end = digits_end(b, end + 1);
        digits = true;
    }
    if !digits {
        return 0.0;
    }
    if matches!(b.get(end), Some(b'e' | b'E')) {
        let at = end + 1 + usize::from(matches!(b.get(end + 1), Some(b'+' | b'-')));
        if b.get(at).is_some_and(u8::is_ascii_digit) {
            end = digits_end(b, at);
        }
    }
    let number = text.get(..end).unwrap_or_default();
    let parsed = if number.contains('_') {
        number.replace('_', "").parse()
    } else {
        number.parse()
    };
    parsed.unwrap_or(0.0)
}

fn digits_end(b: &[u8], from: usize) -> usize {
    let mut at = from;
    while let Some(&c) = b.get(at) {
        let joined = c == b'_' && at > from && b.get(at + 1).is_some_and(u8::is_ascii_digit);
        if !c.is_ascii_digit() && !joined {
            break;
        }
        at += 1;
    }
    at
}

fn word_end(b: &[u8], from: usize) -> usize {
    run_end(b, from, is_word)
}

fn space_end(b: &[u8], from: usize) -> usize {
    run_end(b, from, |c| {
        matches!(c, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
    })
}

fn run_end(b: &[u8], from: usize, fits: impl Fn(u8) -> bool) -> usize {
    let mut at = from;
    while b.get(at).is_some_and(|&c| fits(c)) {
        at += 1;
    }
    at
}

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn is_name(c: u8) -> bool {
    is_word(c) || c == b'.'
}
