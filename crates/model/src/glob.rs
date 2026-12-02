/// GitHub's ruleset patterns, Ruby's `File.fnmatch` with `FNM_PATHNAME` and without escapes:
/// `*` matches within one path segment, `?` one character other than `/`, `[...]` one
/// character other than `/` in the set (with `a-z` ranges, and `!` or `^` first to negate it),
/// `**/` at a segment boundary matches zero or more whole segments. A leading dot in a segment
/// must match a literal dot.
/// A `[` without its `]` matches nothing.
/// The cost is at most a small multiple of the pattern length times the text length, and the
/// stack depth is bounded whatever the pattern.
#[must_use]
pub fn glob(pattern: &str, text: &str) -> bool {
    matches::<true>(pattern, text, usize::MAX) == Some(true)
}

/// The CODEOWNERS form of [`glob`], whose docs do not support `[ ]` ranges: a `[` is itself.
#[must_use]
pub fn codeowners_glob(pattern: &str, text: &str) -> bool {
    codeowners_glob_within(pattern, text, usize::MAX) == Some(true)
}

/// [`codeowners_glob`], or `None` when the match would hold more than `room` heap bytes at
/// once. A match that the literal head of the pattern decides, or whose rest is `*`, `**` or
/// `**/*`, holds none. Any other holds 4 bytes for each byte of the rest of the pattern and of
/// the text when either is not ASCII. When its bounded backtracking does not decide it, it
/// also holds 4 bytes for each character of the rest of the pattern, and, unless the
/// characters after the last wildcard of the pattern miss the end of the text, two rows of
/// one byte more than the characters of the text that they leave. Each list is reserved once
/// at its size.
#[must_use]
pub fn codeowners_glob_within(pattern: &str, text: &str, room: usize) -> Option<bool> {
    matches::<false>(pattern, text, room)
}

const MAX_DEPTH: usize = 64;

trait Unit: Copy + Ord + From<u8> {}

impl Unit for u8 {}

impl Unit for char {}

fn is<U: Unit>(unit: U, byte: u8) -> bool {
    unit == U::from(byte)
}

fn matches<const SETS: bool>(pattern: &str, text: &str, room: usize) -> Option<bool> {
    let bytes = pattern.as_bytes();
    let literal = if SETS {
        memchr::memchr3(b'*', b'?', b'[', bytes)
    } else {
        memchr::memchr2(b'*', b'?', bytes)
    }
    .unwrap_or(bytes.len());
    let (head, tail) = bytes.split_at(literal);
    let Some(path) = text.as_bytes().strip_prefix(head) else {
        return Some(false);
    };
    let segment_start = head.is_empty() || head.ends_with(b"/");
    let leading_dot = SETS && segment_start && path.starts_with(b".");
    match tail {
        b"" => return Some(path.is_empty()),
        b"*" => return Some(!leading_dot && !path.contains(&b'/')),
        b"**" => return Some(!SETS || (!leading_dot && !path.contains(&b'/'))),
        b"**/*" if !SETS => return Some(true),
        b"**/*" if segment_start => return Some(!leading_dot && !has_hidden_child(path)),
        _ => {}
    }
    let hidden = leading_dot || (SETS && has_hidden_child(path));
    if tail.is_ascii() && path.is_ascii() {
        return run(tail, path, (SETS, segment_start, hidden), room);
    }
    let room = room.checked_sub(size_of::<char>() * (tail.len() + path.len()))?;
    let pattern = chars_of(&pattern[literal..]);
    let text = chars_of(&text[literal..]);
    run(&pattern, &text, (SETS, segment_start, hidden), room)
}

fn chars_of(text: &str) -> Vec<char> {
    let mut chars = Vec::with_capacity(text.len());
    chars.extend(text.chars());
    chars
}

fn has_hidden_child(path: &[u8]) -> bool {
    let Some(last) = path.last_chunk::<9>() else {
        return path.windows(2).any(|pair| pair == b"/.");
    };
    let contains_pair = |block: &[u8; 9]| {
        block
            .windows(2)
            .fold(0u8, |found, pair| found | u8::from(pair == b"/."))
            != 0
    };
    let mut rest = path;
    while let Some(block) = rest.first_chunk::<9>() {
        if contains_pair(block) {
            return true;
        }
        rest = &rest[8..];
    }
    rest.len() > 1 && contains_pair(last)
}

fn run<U: Unit>(
    pattern: &[U],
    text: &[U],
    (sets, segment_start, hidden): (bool, bool, bool),
    room: usize,
) -> Option<bool> {
    if hidden {
        return tokens_match::<_, true>(pattern, text, (sets, segment_start), room);
    }
    let mut budget = (pattern.len() + 1) * (text.len() + 1);
    match backtrack(pattern, text, sets, &mut budget, 0, segment_start) {
        Some(found) => Some(found),
        None => tokens_match::<_, false>(pattern, text, (sets, segment_start), room),
    }
}

#[derive(Clone, Copy)]
enum Token<'p, U> {
    Unit(U),
    One,
    Set(&'p [U], bool),
    Never,
    InSegment,
    Anything,
    Segments,
}

#[inline]
fn next_token<U: Unit>(
    pattern: &[U],
    sets: bool,
    segment_start: bool,
) -> Option<(Token<'_, U>, usize)> {
    let &first = pattern.first()?;
    let at = |i: usize| pattern.get(i).copied();
    let star = |i: usize| at(i).is_some_and(|u| is(u, b'*'));
    Some(if is(first, b'*') {
        if !star(1) {
            (Token::InSegment, 1)
        } else if (!sets || segment_start) && at(2).is_some_and(|u| is(u, b'/')) {
            (Token::Segments, 3)
        } else if sets {
            let stars = pattern.iter().take_while(|&&u| is(u, b'*')).count();
            (Token::InSegment, stars)
        } else {
            (Token::Anything, 2)
        }
    } else if is(first, b'?') {
        (Token::One, 1)
    } else if sets && is(first, b'[') {
        set(pattern)
    } else {
        (Token::Unit(first), 1)
    })
}

fn set<U: Unit>(pattern: &[U]) -> (Token<'_, U>, usize) {
    let negated = pattern.get(1).is_some_and(|&u| is(u, b'!') || is(u, b'^'));
    let start = if negated { 2 } else { 1 };
    let mut i = start;
    loop {
        match pattern.get(i) {
            None => return (Token::Never, pattern.len()),
            Some(&u) if is(u, b']') => {
                let body = pattern.get(start..i).unwrap_or_default();
                return (Token::Set(body, negated), i + 1);
            }
            Some(_) => {
                let range = pattern.get(i + 1).is_some_and(|&u| is(u, b'-'))
                    && pattern.get(i + 2).is_some_and(|&u| !is(u, b']'));
                i += if range { 3 } else { 1 };
            }
        }
    }
}

fn in_set<U: Unit>(body: &[U], unit: U) -> bool {
    let mut i = 0;
    while let Some(&lo) = body.get(i) {
        match (body.get(i + 1), body.get(i + 2)) {
            (Some(&dash), Some(&hi)) if is(dash, b'-') => {
                if unit == lo || unit == hi || (lo <= unit && unit <= hi) {
                    return true;
                }
                i += 3;
            }
            _ => {
                if unit == lo {
                    return true;
                }
                i += 1;
            }
        }
    }
    false
}

fn fits<U: Unit>(token: Token<'_, U>, unit: U) -> bool {
    match token {
        Token::Unit(u) => unit == u,
        Token::One => !is(unit, b'/'),
        Token::Set(body, negated) => !is(unit, b'/') && in_set(body, unit) != negated,
        _ => false,
    }
}

fn backtrack<U: Unit>(
    mut pattern: &[U],
    mut text: &[U],
    sets: bool,
    budget: &mut usize,
    depth: usize,
    mut segment_start: bool,
) -> Option<bool> {
    if depth > MAX_DEPTH {
        return None;
    }
    loop {
        let Some((token, len)) = next_token(pattern, sets, segment_start) else {
            return Some(text.is_empty());
        };
        *budget = budget.checked_sub(len)?;
        let rest = pattern.get(len..).unwrap_or_default();
        let slash = |u: &U| is(*u, b'/');
        match token {
            Token::Anything if rest.is_empty() => return Some(true),
            Token::InSegment if rest.is_empty() => {
                *budget = budget.checked_sub(text.len())?;
                return Some(!text.iter().any(slash));
            }
            Token::Segments => {
                *budget = budget.checked_sub(text.len())?;
                if backtrack(rest, text, sets, budget, depth + 1, true)? {
                    return Some(true);
                }
                for (at, u) in text.iter().enumerate() {
                    let after = text.get(at + 1..).unwrap_or_default();
                    if slash(u) && backtrack(rest, after, sets, budget, depth + 1, true)? {
                        return Some(true);
                    }
                }
                return Some(false);
            }
            Token::Anything | Token::InSegment => {
                let end = match token {
                    Token::Anything => text.len(),
                    _ => text.iter().position(slash).unwrap_or(text.len()),
                };
                for at in 0..=end {
                    let after = text.get(at..).unwrap_or_default();
                    if backtrack(rest, after, sets, budget, depth + 1, false)? {
                        return Some(true);
                    }
                }
                return Some(false);
            }
            fixed => match text.split_first() {
                Some((&u, after)) if fits(fixed, u) => {
                    (pattern, text) = (rest, after);
                    segment_start = matches!(fixed, Token::Unit(v) if is(v, b'/'));
                }
                _ => return Some(false),
            },
        }
    }
}

fn leading_dot_at<U: Unit>(text: &[U], at: usize, segment_start: bool) -> bool {
    text.get(at).is_some_and(|&u| is(u, b'.'))
        && at
            .checked_sub(1)
            .map_or(segment_start, |i| is(text[i], b'/'))
}

const BOUNDARY: u32 = 1 << 31;

struct Tokens<'p, U> {
    pattern: &'p [U],
    sets: bool,
    starts: Vec<u32>,
}

impl<'p, U: Unit> Tokens<'p, U> {
    fn of(pattern: &'p [U], sets: bool, segment_start: bool) -> Option<Self> {
        let mut starts = Vec::with_capacity(pattern.len());
        let (mut at, mut boundary) = (0, segment_start);
        while let Some((token, len)) =
            next_token(pattern.get(at..).unwrap_or_default(), sets, boundary)
        {
            let start = u32::try_from(at).ok().filter(|&at| at < BOUNDARY)?;
            starts.push(if boundary { start | BOUNDARY } else { start });
            boundary =
                matches!(token, Token::Segments) || matches!(token, Token::Unit(v) if is(v, b'/'));
            at += len;
        }
        Some(Self {
            pattern,
            sets,
            starts,
        })
    }

    fn at(&self, start: u32) -> Token<'p, U> {
        let rest = self.pattern.get((start & !BOUNDARY) as usize..);
        next_token(rest.unwrap_or_default(), self.sets, start & BOUNDARY != 0)
            .map_or(Token::Never, |(token, _)| token)
    }
}

fn tokens_match<U: Unit, const HIDDEN: bool>(
    pattern: &[U],
    text: &[U],
    (sets, segment_start): (bool, bool),
    room: usize,
) -> Option<bool> {
    let room = room.checked_sub(size_of::<u32>() * pattern.len())?;
    let Some(tokens) = Tokens::of(pattern, sets, segment_start) else {
        return Some(false);
    };
    let mut starts = &tokens.starts[..];
    let mut text = text;
    while let Some((&start, before)) = starts.split_last() {
        let last = tokens.at(start);
        if matches!(last, Token::InSegment | Token::Anything | Token::Segments) {
            return table::<_, HIDDEN>((&tokens, starts), text, segment_start, room);
        }
        let Some((&u, rest)) = text.split_last() else {
            return Some(false);
        };
        if !fits(last, u) {
            return Some(false);
        }
        if HIDDEN && leading_dot_at(text, rest.len(), segment_start) {
            return table::<_, true>((&tokens, starts), text, segment_start, room);
        }
        (starts, text) = (before, rest);
    }
    Some(text.is_empty())
}

fn table<U: Unit, const HIDDEN: bool>(
    (tokens, starts): (&Tokens<'_, U>, &[u32]),
    text: &[U],
    segment_start: bool,
    room: usize,
) -> Option<bool> {
    let n = text.len();
    room.checked_sub(2 * (n + 1))?;
    let mut later = vec![false; n + 1];
    let mut row = vec![false; n + 1];
    later[n] = true;
    for token in starts.iter().rev().map(|&start| tokens.at(start)) {
        let mut slash_ahead = false;
        for j in (0..=n).rev() {
            let u = text.get(j).copied();
            let in_segment = u.is_some_and(|u| !is(u, b'/'));
            let next = |r: &[bool]| r.get(j + 1).copied().unwrap_or(false);
            let hidden = HIDDEN && leading_dot_at(text, j, segment_start);
            row[j] = match token {
                Token::InSegment => !hidden && (later[j] || (in_segment && next(&row))),
                Token::Anything => later[j] || (u.is_some() && next(&row)),
                Token::Segments => {
                    slash_ahead = !hidden
                        && (slash_ahead || (u.is_some_and(|u| is(u, b'/')) && next(&later)));
                    later[j] || slash_ahead
                }
                Token::One | Token::Set(_, _) if hidden => false,
                fixed => u.is_some_and(|u| fits(fixed, u)) && next(&later),
            };
        }
        std::mem::swap(&mut row, &mut later);
    }
    Some(later[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_ranges_and_negation_follow_rubys_fnmatch() {
        for (pattern, text, want) in [
            (
                "refs/heads/v[2-9][13579].x-staging",
                "refs/heads/v25.x-staging",
                true,
            ),
            (
                "refs/heads/v[2-9][13579].x-staging",
                "refs/heads/v24.x-staging",
                false,
            ),
            (
                "refs/heads/v[2-9][13579].x-staging",
                "refs/heads/v15.x-staging",
                false,
            ),
            ("[!a]", "b", true),
            ("[!a]", "a", false),
            ("[^a]", "a", false),
            ("[a-]", "-", true),
            ("[z-a]", "z", true),
            ("[z-a]", "m", false),
            ("a[/]b", "a/b", false),
            ("v[1", "v[1", false),
            ("[]a]", "]a]", false),
            ("*[0-9]", "release-7", true),
        ] {
            assert_eq!(glob(pattern, text), want, "{pattern} against {text}");
        }
        assert!(codeowners_glob("docs/[1]", "docs/[1]"));
        assert!(!codeowners_glob("docs/[1]", "docs/1"));
    }

    #[test]
    fn only_a_literal_dot_matches_the_start_of_a_hidden_component() {
        for (pattern, text, expected) in [
            ("src/**", "src/.env", false),
            ("src/*", "src/.env", false),
            ("src/**/*", "src/pkg/.cache/data", false),
            ("src/**/.env", "src/pkg/.env", true),
            ("src/**/.env", "src/.cache/.env", false),
            ("**/.config/*", ".config/é", true),
            ("**/main", ".config/main", false),
            ("src/*.env", "src/.env", false),
            ("src/**/*.env", "src/pkg/.env", false),
            ("**/?env", "pkg/.env", false),
            ("**/[.]env", "pkg/.env", false),
            ("src*/**/?.txt", "src/.cache/a.txt", false),
            ("src/v*", "src/v.1", true),
        ] {
            assert_eq!(glob(pattern, text), expected, "{pattern} against {text}");
        }
        assert!(codeowners_glob("src/**/*", "src/.cache/data"));
    }

    #[test]
    fn recursive_globs_detect_a_hidden_name_at_any_byte_offset() {
        for length in 1..=24 {
            let directory = "a".repeat(length);
            assert!(!glob("**/*", &format!("{directory}/.x")));
            assert!(!glob("**/*", &format!("{directory}/.x/leaf")));
            assert!(glob("**/*", &format!("{directory}/x.y")));
        }
    }

    #[test]
    fn ruleset_globs_match_unicode_text() {
        for (pattern, text, want) in [
            ("refs/heads/v?", "refs/heads/vé", true),
            ("refs/heads/v??", "refs/heads/vé", false),
            ("refs/heads/[éa]", "refs/heads/é", true),
            ("refs/heads/[a-z]", "refs/heads/é", false),
            ("*é", "café", true),
            ("refs/heads/*", "refs/heads/vé", true),
            ("refs/heads/*", "refs/heads/vé/hotfix", false),
            ("refs/heads/**/*", "refs/heads/vé/hotfix", true),
        ] {
            assert_eq!(glob(pattern, text), want, "{pattern} against {text}");
        }
    }

    #[test]
    fn a_pattern_of_a_million_segments_stays_on_a_small_stack() {
        // Given patterns of 100000 and 1000000 `**/` that a recursive match would nest into
        let small_stack = std::thread::Builder::new().stack_size(256 * 1024);
        // When they meet a short text on a thread with a 256 KiB stack
        let answers = small_stack
            .spawn(|| {
                (
                    glob(&format!("{}x", "**/".repeat(1_000_000)), "a/b"),
                    glob(&format!("{}main.rs", "**/".repeat(100_000)), "main.rs"),
                    codeowners_glob(&format!("{}x", "**/".repeat(1_000_000)), "a/x"),
                )
            })
            .unwrap()
            .join()
            .unwrap();
        // Then they answer without overflowing it
        assert_eq!(answers, (false, true, true));
    }

    #[test]
    fn a_glob_holds_room_only_for_the_lists_its_match_needs() {
        // Given a text that is not ASCII, whose rest after `b` holds 100000 times `é` in 200000
        // bytes, the rest `*é*` of 4 bytes that bounded backtracking decides, and the rest of
        // 70 times `*é` in 210 bytes that nests too deep for it, whose table holds 4 bytes for
        // each of its 140 characters and two rows of one byte more than the 99999 characters
        // before its last `é`
        let text = format!("b{}", "é".repeat(100_000));
        let deep = format!("b{}", "*é".repeat(70));
        let copies = |rest: usize| 4 * (rest + 200_000);
        let table = copies(210) + 4 * 140 + 2 * 100_000;
        // And an ASCII rest of 70 times `*a` and a `b` that nests too deep, against 100 times
        // `a`, whose last `b` misses the end of the text, so that it holds only 4 bytes for each
        // of its 141 characters
        let (ascii, letters) = (format!("{}b", "*a".repeat(70)), "a".repeat(100));
        // When the globs run without room, within one byte less than what they hold, within
        // exactly that and without a bound
        let answers = [
            codeowners_glob_within("a*é*", &text, 0),
            codeowners_glob_within("b*", &text, 0),
            codeowners_glob_within("b**/*", &text, 0),
            codeowners_glob_within("?", "x", 0),
            codeowners_glob_within("b*é*", &text, copies(4) - 1),
            codeowners_glob_within("b*é*", &text, copies(4)),
            codeowners_glob_within(&deep, &text, table - 1),
            codeowners_glob_within(&deep, &text, table),
            codeowners_glob_within(&deep, &text, usize::MAX),
            codeowners_glob_within(&ascii, &letters, 4 * 141 - 1),
            codeowners_glob_within(&ascii, &letters, 4 * 141),
        ];
        // Then a match needs room only for the lists it reads, and exactly what they hold
        assert_eq!(
            answers,
            [
                Some(false),
                Some(true),
                Some(true),
                Some(true),
                None,
                Some(true),
                None,
                Some(true),
                Some(true),
                None,
                Some(false)
            ]
        );
    }
}
