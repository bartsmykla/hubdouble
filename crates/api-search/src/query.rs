use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::{ControlFlow, Range};
use std::sync::LazyLock;

use hubdouble_model::{ReactionContent, StateReason, Timestamp, civil_from_days};
use num_bigint::{BigInt, BigUint, Sign};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Is {
    Pull,
    Issue,
    Open,
    Closed,
    Merged,
    Unmerged,
    Draft,
    Locked,
    Unlocked,
    Public,
    Private,
    Queued,
    Archived,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SortKey {
    BestMatch,
    Created,
    Updated,
    Comments,
    Reactions(Option<ReactionContent>),
    Interactions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Person {
    Author,
    Assignee,
    Mentions,
    Commenter,
    Involves,
    ReviewedBy,
    ReviewRequested,
    UserReviewRequested,
    TeamReviewRequestedUser,
    ReviewInvolves,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Count {
    Comments,
    Reactions,
    Interactions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum When {
    Created,
    Updated,
    Closed,
    Merged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Review {
    None,
    Required,
    Approved,
    ChangesRequested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Missing {
    Label,
    Assignee,
    Milestone,
    Project,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Pending,
    Success,
    Failure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bounds<T> {
    pub(crate) low: Option<T>,
    pub(crate) high: Option<T>,
}

impl<T: PartialOrd + Copy> Bounds<T> {
    pub(crate) fn admits(&self, value: T) -> bool {
        self.low.is_none_or(|low| value >= low) && self.high.is_none_or(|high| value <= high)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Filter<'q> {
    Repo(&'q str),
    Owner(&'q str),
    Is(Is),
    Head(&'q str),
    Base(&'q str),
    Person(Person, &'q str),
    Team(&'q str),
    TeamReviewRequested(&'q str),
    Label(Vec<&'q str>),
    Milestone,
    Project,
    Status(Status),
    Language(&'static str),
    Count(Count, Bounds<i64>),
    Date(When, Bounds<Timestamp>),
    Draft(bool),
    Archived(bool),
    Review(Review),
    Missing(Missing),
    LinkedPull,
    LinkedIssue,
    Reason(StateReason),
    InProgress,
}

impl Filter<'_> {
    fn joined_kind(&self) -> Option<usize> {
        match self {
            Filter::Head(_) => Some(0),
            Filter::Base(_) => Some(1),
            Filter::Person(Person::Author, _) => Some(2),
            Filter::Person(Person::Involves, _) => Some(3),
            Filter::Language(_) => Some(4),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Clause<'q> {
    pub(crate) negated: bool,
    pub(crate) any: Vec<Filter<'q>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag names one field that a search reads"
)]
pub(crate) struct Scope {
    pub(crate) title: bool,
    pub(crate) body: bool,
    pub(crate) comments: bool,
    /// Whether a SHA finds the pull requests that hold its commit and an issue number finds
    /// its issue, which only a search without a positive `in:` value does, also when the
    /// value names no known field.
    pub(crate) ids: bool,
}

/// A word of the search text without its quotes. The tokens of a quoted word are a phrase,
/// and one field must hold all the tokens of a word without quotes, in any order.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Word {
    pub(crate) text: String,
    pub(crate) quoted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Node<'q> {
    Term {
        negated: bool,
        term: Word,
    },
    Filter {
        negated: bool,
        filter: Filter<'q>,
    },
    Any(Vec<Node<'q>>),
    /// Words that one field must hold all of: the title, the body, or the comments.
    OneField(Vec<Word>),
}

impl<'q> Node<'q> {
    fn filters<'n>(&'n self, out: &mut Vec<(bool, &'n Filter<'q>)>) {
        match self {
            Node::Filter { negated, filter } => out.push((*negated, filter)),
            Node::Any(nodes) => {
                for node in nodes {
                    node.filters(out);
                }
            }
            Node::Term { .. } | Node::OneField(_) => {}
        }
    }

    fn every_term<'n>(&'n self, out: &mut Vec<&'n Word>) {
        match self {
            Node::Term { term, .. } => out.push(term),
            Node::OneField(words) => out.extend(words),
            Node::Any(nodes) => {
                for node in nodes {
                    node.every_term(out);
                }
            }
            Node::Filter { .. } => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag records one fact of the parse that the search reads"
)]
pub(crate) struct Query<'q> {
    pub(crate) repos: Vec<&'q str>,
    /// Repositories that a REST `-repo:` takes out of the scope that `repos` names.
    pub(crate) dropped_repos: Vec<&'q str>,
    pub(crate) owners: Vec<&'q str>,
    /// Owners that a REST `-user:` or `-org:` takes out of the scope that `owners` names.
    pub(crate) dropped_owners: Vec<&'q str>,
    /// Whether a REST `is:` qualifier, not `type:`, names issues or pull requests.
    pub(crate) is_kind: bool,
    /// Whether a REST `status:` names an issue status, which GitHub knows only in a scope of
    /// organizations and their repositories.
    pub(crate) issue_status: bool,
    pub(crate) clauses: Vec<Clause<'q>>,
    joined: [Option<usize>; 5],
    pub(crate) scope: Scope,
    in_named: bool,
    pub(crate) terms: Vec<Word>,
    pub(crate) excluded: Vec<Word>,
    /// Words joined by `OR` beside a required word: they find nothing more, as GitHub reads
    /// them, but rank and light the items that hold them.
    pub(crate) optional: Vec<Word>,
    pub(crate) groups: Vec<Node<'q>>,
    /// Each word of the text that `NOT` does not negate, in query order, as Lucene's
    /// highlighter reads the clauses of a query: its text without quotes, and whether it is
    /// quoted.
    pub(crate) lit: Vec<(&'q str, bool)>,
    pub(crate) sort: SortKey,
    pub(crate) ascending: bool,
    /// The later valid keys of the `sort:` qualifiers and their comma lists, in query order,
    /// each of which orders the ties of the keys before it. No key repeats one before it.
    pub(crate) then: Vec<(SortKey, bool)>,
    pub(crate) refusal: Option<Refusal<'q>>,
    pub(crate) text_chars: usize,
    /// The issue numbers that the text names, sorted and once each: each word between ASCII
    /// spaces, tabs or line ends that holds a text token or part of one, without one quote at
    /// each end, that is ASCII digits with no leading zero after an optional `#`. A word with
    /// another character, such as `(14780)` or a non-breaking space, names none.
    pub(crate) numbers: Vec<i64>,
}

/// Why REST search refuses a query with a 422. Of several, [`Query::refusal`] keeps the one
/// that GitHub answers first: only operators, else an unknown issue status, else a value of
/// `created:`, `updated:`, `merged:`, `closed:`, `comments:`, `reactions:` or `interactions:`,
/// the first of those names and of one name the first in the text, else a `project:`, else a
/// `linked:` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal<'q> {
    OnlyOperators,
    NotNumeric(&'q str),
    Reversed(&'q str, &'q str),
    NotDate(&'q str),
    Year(i64, &'q str),
    Status,
    Project,
    Linked,
    LinkedType,
}

impl Refusal<'_> {
    fn rank(self) -> u8 {
        match self {
            Refusal::OnlyOperators => 0,
            Refusal::Status => 1,
            Refusal::NotNumeric(_)
            | Refusal::Reversed(..)
            | Refusal::NotDate(_)
            | Refusal::Year(..) => 2,
            Refusal::Project => 3,
            Refusal::Linked | Refusal::LinkedType => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok<'q> {
    Open,
    Close,
    Word(&'q str, usize, usize),
    Text(&'q str, usize),
}

fn toks(text: &str) -> (Vec<Tok<'_>>, (usize, usize)) {
    let mut out = Vec::new();
    let mut parens = (0, 0);
    for (at, token) in tokens(text).enumerate() {
        let first = out.len();
        if token.starts_with('(') && token.contains(':') {
            push_toks(token, Tok::Text, &mut out);
        } else {
            push_toks(token, |word, parens| Tok::Word(word, parens, at), &mut out);
        }
        if out[first..]
            .iter()
            .all(|t| matches!(t, Tok::Open | Tok::Close))
        {
            parens.0 += token.chars().count();
            parens.1 += 1;
        }
    }
    (out, parens)
}

fn push_toks<'q>(token: &'q str, word: impl Fn(&'q str, usize) -> Tok<'q>, out: &mut Vec<Tok<'q>>) {
    let mut rest = token;
    while let Some(inner) = rest.strip_prefix('(') {
        out.push(Tok::Open);
        rest = inner;
    }
    let surplus = rest
        .matches(')')
        .count()
        .saturating_sub(rest.matches('(').count());
    let mut closes = 0;
    while closes < surplus && rest.ends_with(')') {
        rest = &rest[..rest.len() - 1];
        closes += 1;
    }
    if !rest.is_empty() {
        let parens = token.len() - rest.len();
        out.push(word(rest, parens));
    }
    out.extend(std::iter::repeat_n(Tok::Close, closes));
}

const DEPTH: usize = 256;

fn paired_within(toks: Vec<Tok<'_>>, depth: usize) -> Vec<Tok<'_>> {
    let (mut open, mut dropped) = (0, 0);
    toks.into_iter()
        .filter(|tok| match tok {
            Tok::Open if open == depth => {
                dropped += 1;
                false
            }
            Tok::Open => {
                open += 1;
                true
            }
            Tok::Close if dropped > 0 => {
                dropped -= 1;
                false
            }
            Tok::Close if open == 0 => false,
            Tok::Close => {
                open -= 1;
                true
            }
            _ => true,
        })
        .collect()
}

pub(crate) fn is_operator(word: &str) -> bool {
    matches!(word, "AND" | "OR" | "NOT")
}

fn operators_join_words(words: &[&str]) -> bool {
    let word = |i: usize| words.get(i).is_some_and(|w| !is_operator(w));
    let negation = |i: usize| words.get(i) == Some(&"NOT");
    words.iter().enumerate().all(|(i, w)| match *w {
        "AND" | "OR" => i > 0 && word(i - 1) && (word(i + 1) || negation(i + 1)),
        "NOT" => word(i + 1),
        _ => true,
    })
}

fn empty_quote_leads(words: &[&str]) -> bool {
    words.first().is_some_and(|w| w.starts_with("\"\"")) && words.iter().any(|w| *w != "\"\"")
}

fn without_operator(value: &str) -> &str {
    [">=", "<=", ">", "<"]
        .iter()
        .filter_map(|op| value.strip_prefix(op))
        .find(|rest| !rest.trim_start_matches(RUBY_SPACE).is_empty())
        .unwrap_or(value)
}

fn word(text: &str) -> &str {
    text.find(RUBY_SPACE).map_or(text, |end| &text[..end])
}

fn operand(value: &str) -> &str {
    let unsigned = without_operator(value);
    if unsigned == value {
        unsigned.trim_matches(RUBY_SPACE)
    } else {
        word(unsigned.trim_start_matches(RUBY_SPACE))
    }
}

fn range_ends(value: &str) -> Option<(&str, &str)> {
    let mut rest = value.trim_start_matches(RUBY_SPACE);
    while !rest.is_empty() {
        let run = word(rest);
        for end in run.char_indices().map(|(at, c)| at + c.len_utf8()).rev() {
            let Some(after) = rest[end..]
                .trim_start_matches(RUBY_SPACE)
                .strip_prefix("..")
            else {
                continue;
            };
            let high = after
                .strip_prefix('.')
                .map(|tail| word(tail.trim_start_matches(RUBY_SPACE)))
                .filter(|high| !high.is_empty())
                .unwrap_or_else(|| word(after.trim_start_matches(RUBY_SPACE)));
            if !high.is_empty() {
                return Some((&run[..end], high));
            }
        }
        rest = rest[run.len()..].trim_start_matches(RUBY_SPACE);
    }
    None
}

fn backwards((low, high): (&str, &str)) -> bool {
    low > high && low != "*" && high != "*"
}

fn count_refusal<'v>(value: &'v str) -> Option<Refusal<'v>> {
    let unsigned = without_operator(value);
    let bare = operand(value);
    let Some((low, high)) = range_ends(bare).filter(|_| unsigned == value) else {
        return ruby_number(bare)
            .is_none()
            .then_some(Refusal::NotNumeric(bare));
    };
    let number = |end: &'v str| {
        if end == "*" {
            Some(None)
        } else {
            ruby_number(end).map(Some)
        }
    };
    match (number(low), number(high)) {
        (None, _) => Some(Refusal::NotNumeric(low)),
        (_, None) => Some(Refusal::NotNumeric(high)),
        (Some(Some(a)), Some(Some(b))) if a.order(&b) == Ordering::Greater => {
            Some(Refusal::Reversed(low, high))
        }
        _ => None,
    }
}

#[derive(Debug)]
enum RubyNumber<'a> {
    Integer(RubyInteger<'a>),
    Float(f64),
}

impl RubyNumber<'_> {
    fn order(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Integer(a), Self::Integer(b)) => a.order(b),
            (Self::Integer(a), Self::Float(b)) => a.against(*b),
            (Self::Float(a), Self::Integer(b)) => b.against(*a).reverse(),
            (Self::Float(a), Self::Float(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct RubyInteger<'a> {
    negative: bool,
    radix: u32,
    digits: &'a str,
}

const DOUBLE_BITS: u64 = 1100;

impl RubyInteger<'_> {
    fn significant(&self) -> impl Iterator<Item = u8> + Clone + '_ {
        self.digits
            .bytes()
            .filter_map(|b| char::from(b).to_digit(self.radix))
            .filter_map(|d| u8::try_from(d).ok())
            .skip_while(|&d| d == 0)
    }

    fn sign(&self) -> i8 {
        match (self.significant().next().is_none(), self.negative) {
            (true, _) => 0,
            (false, true) => -1,
            (false, false) => 1,
        }
    }

    fn bit_length(&self) -> (u64, u64) {
        let count = u128::try_from(self.significant().count()).unwrap_or(u128::MAX);
        let scaled = |n: u128, log2_ten: u128| {
            u64::try_from(n.saturating_mul(log2_ten) / 1_000_000_000_000_000 + 1)
                .unwrap_or(u64::MAX)
        };
        if self.radix.is_power_of_two() {
            let first = self
                .significant()
                .next()
                .map_or(0, |d| 8 - d.leading_zeros());
            let width = u128::from(self.radix.trailing_zeros());
            let exact = count
                .saturating_sub(1)
                .saturating_mul(width)
                .saturating_add(u128::from(first));
            let exact = u64::try_from(exact).unwrap_or(u64::MAX);
            (exact, exact)
        } else {
            (
                scaled(count.saturating_sub(1), 3_321_928_094_887_362),
                scaled(count, 3_321_928_094_887_363),
            )
        }
    }

    fn magnitude(&self) -> BigUint {
        let digits: Vec<u8> = self.significant().collect();
        if self.radix.is_power_of_two() {
            BigUint::from_radix_be(&digits, self.radix).unwrap_or_default()
        } else {
            decimal(&digits, &mut HashMap::new())
        }
    }

    fn value(&self) -> BigInt {
        let sign = if self.negative {
            Sign::Minus
        } else {
            Sign::Plus
        };
        BigInt::from_biguint(sign, self.magnitude())
    }

    fn order(&self, other: &Self) -> Ordering {
        let sign = self.sign();
        sign.cmp(&other.sign()).then_with(|| {
            if sign == 0 {
                return Ordering::Equal;
            }
            let size = if self.radix == other.radix {
                let (a, b) = (self.significant(), other.significant());
                a.clone()
                    .count()
                    .cmp(&b.clone().count())
                    .then_with(|| a.cmp(b))
            } else {
                let ((a_low, a_high), (b_low, b_high)) = (self.bit_length(), other.bit_length());
                if a_high < b_low {
                    Ordering::Less
                } else if b_high < a_low {
                    Ordering::Greater
                } else {
                    self.magnitude().cmp(&other.magnitude())
                }
            };
            if sign < 0 { size.reverse() } else { size }
        })
    }

    fn against(&self, real: f64) -> Ordering {
        if real.is_nan() {
            return Ordering::Equal;
        }
        if real.is_infinite() {
            return if real > 0.0 {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        let sign = self.sign();
        if sign != 0 && self.bit_length().0 > DOUBLE_BITS {
            return sign.cmp(&0);
        }
        let floor = real.floor();
        self.value().cmp(&integral(floor)).then(if real > floor {
            Ordering::Less
        } else {
            Ordering::Equal
        })
    }
}

fn decimal(digits: &[u8], powers: &mut HashMap<usize, BigUint>) -> BigUint {
    if digits.len() <= 1024 {
        return BigUint::from_radix_be(digits, 10).unwrap_or_default();
    }
    let low = digits.len() / 2;
    let (high, rest) = digits.split_at(digits.len() - low);
    let (high, rest) = (decimal(high, powers), decimal(rest, powers));
    let power = powers
        .entry(low)
        .or_insert_with(|| BigUint::from(10_u8).pow(u32::try_from(low).unwrap_or(u32::MAX)));
    high * &*power + rest
}

fn integral(value: f64) -> BigInt {
    let bits = value.abs().to_bits();
    let exponent = bits >> 52;
    let mantissa = (bits & ((1 << 52) - 1)) | (1 << 52);
    let magnitude = if exponent == 0 {
        BigUint::default()
    } else if exponent < 1075 {
        let right = u32::try_from(1075 - exponent).unwrap_or(u32::MAX);
        BigUint::from(mantissa.checked_shr(right).unwrap_or(0))
    } else {
        BigUint::from(mantissa) << (exponent - 1075)
    };
    let sign = if value < 0.0 { Sign::Minus } else { Sign::Plus };
    BigInt::from_biguint(sign, magnitude)
}

fn digit_run(text: &str, radix: u32) -> usize {
    let bytes = text.as_bytes();
    let digit = |at: usize| {
        bytes
            .get(at)
            .is_some_and(|&b| char::from(b).is_digit(radix))
    };
    if !digit(0) {
        return 0;
    }
    let mut end = 1;
    loop {
        if digit(end) {
            end += 1;
        } else if bytes.get(end) == Some(&b'_') && digit(end + 1) {
            end += 2;
        } else {
            return end;
        }
    }
}

const RUBY_SPACE: [char; 6] = [' ', '\t', '\n', '\x0B', '\x0C', '\r'];
const RUBY_STRIP: [char; 7] = ['\0', ' ', '\t', '\n', '\x0B', '\x0C', '\r'];

fn ruby_number(text: &str) -> Option<RubyNumber<'_>> {
    ruby_integer(text)
        .map(RubyNumber::Integer)
        .or_else(|| ruby_float(text).map(RubyNumber::Float))
}

fn ruby_integer(text: &str) -> Option<RubyInteger<'_>> {
    let text = text.trim_matches(RUBY_SPACE);
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let prefixed = |prefix: &str| {
        unsigned
            .get(..2)
            .filter(|start| start.eq_ignore_ascii_case(prefix))
            .and_then(|_| unsigned.get(2..))
    };
    let (radix, digits) = [("0b", 2), ("0o", 8), ("0d", 10), ("0x", 16)]
        .into_iter()
        .find_map(|(prefix, radix)| prefixed(prefix).map(|digits| (radix, digits)))
        .unwrap_or(if unsigned.starts_with('0') {
            (8, unsigned)
        } else {
            (10, unsigned)
        });
    if digits.is_empty() || digit_run(digits, radix) != digits.len() {
        return None;
    }
    Some(RubyInteger {
        negative: text.starts_with('-'),
        radix,
        digits,
    })
}

fn ruby_float(text: &str) -> Option<f64> {
    let text = text.trim_matches(RUBY_SPACE);
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let hex = unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"));
    let (radix, body, exponent_marks) = match hex {
        Some(body) => (16, body, ['p', 'P']),
        None => (10, unsigned, ['e', 'E']),
    };
    let int = digit_run(body, radix);
    let dotted = body[int..].strip_prefix('.');
    let (frac, rest) = match dotted {
        Some(after) => after.split_at(digit_run(after, radix)),
        None => ("", &body[int..]),
    };
    if int == 0 && frac.is_empty() && (hex.is_none() || dotted.is_none()) {
        return None;
    }
    let (exponent, rest) = match rest.strip_prefix(exponent_marks) {
        Some(after) => {
            let digits = after.strip_prefix(['+', '-']).unwrap_or(after);
            let end = after.len() - digits.len() + digit_run(digits, 10);
            if end == after.len() - digits.len() {
                return None;
            }
            after.split_at(end)
        }
        None => ("", rest),
    };
    if !rest.is_empty() {
        return None;
    }
    let value = if hex.is_some() {
        ruby_hex(&body[..int], frac, exponent)
    } else if unsigned.contains('_') {
        unsigned.replace('_', "").parse().ok()?
    } else {
        unsigned.parse().ok()?
    };
    Some(if text.starts_with('-') { -value } else { value })
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "the value is a whole number inside the i32 range"
)]
fn int_end(text: &str) -> Option<(i64, i64)> {
    let value = java_double(text)?;
    if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&value) {
        return None;
    }
    let truncated = value.trunc() as i64;
    let fraction = value.fract() != 0.0;
    Some((
        truncated + i64::from(fraction && value > 0.0),
        truncated - i64::from(fraction && value < 0.0),
    ))
}

fn java_double(text: &str) -> Option<f64> {
    let text = text.trim_matches(|c: char| c <= ' ');
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let decimal = |b: u8| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-');
    let value = if let Some(body) = unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        java_hex(body)?
    } else if unsigned.bytes().all(decimal) {
        unsigned.parse().ok()?
    } else {
        return None;
    };
    Some(if text.starts_with('-') { -value } else { value })
}

fn java_hex(body: &str) -> Option<f64> {
    let (mantissa, exponent) = body.split_once(['p', 'P'])?;
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let power = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
    let hex = |part: &str| part.bytes().all(|b| b.is_ascii_hexdigit());
    if int.len() + frac.len() == 0
        || !hex(int)
        || !hex(frac)
        || power.is_empty()
        || !power.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut digits = int
        .bytes()
        .chain(frac.bytes())
        .filter_map(|b| char::from(b).to_digit(16))
        .skip_while(|&d| d == 0);
    let top = digits
        .by_ref()
        .take(16)
        .fold(0_u64, |m, d| m << 4 | u64::from(d));
    if top == 0 {
        return Some(0.0);
    }
    let (mut rest, mut sticky) = (0_i64, false);
    for d in digits {
        rest += 1;
        sticky |= d != 0;
    }
    let negative = exponent.starts_with('-');
    let Ok(power) = power.parse::<i32>() else {
        return Some(if negative { 0.0 } else { f64::INFINITY });
    };
    let power = if negative {
        -i64::from(power)
    } else {
        i64::from(power)
    };
    let scale = power - 4 * i64::try_from(frac.len()).ok()? + 4 * rest;
    Some(nearest(top, sticky, scale))
}

fn nearest(top: u64, sticky: bool, scale: i64) -> f64 {
    let width = i64::from(top.bit_width());
    let lead = scale + width - 1;
    if lead > 1023 {
        return f64::INFINITY;
    }
    let kept_bits = if lead >= -1022 { 53 } else { 1075 + lead };
    let drop = width - kept_bits;
    let top = u128::from(top);
    let (mut kept, round, sticky) = if drop <= 0 {
        let left = u32::try_from(-drop).unwrap_or(0);
        (top << left, false, sticky)
    } else {
        let drop = u32::try_from(drop.min(100)).unwrap_or(100);
        let below = top & ((1 << (drop - 1)) - 1);
        (
            top >> drop,
            (top >> (drop - 1)) & 1 == 1,
            sticky || below != 0,
        )
    };
    if round && (sticky || kept & 1 == 1) {
        kept += 1;
    }
    let kept = u64::try_from(kept).unwrap_or(0);
    let bits = if lead >= -1022 {
        (u64::try_from(lead + 1023).unwrap_or(0) << 52) + kept - (1 << 52)
    } else {
        kept
    };
    f64::from_bits(bits)
}

fn ruby_hex(int: &str, frac: &str, exponent: &str) -> f64 {
    let digits = |part: &str| {
        part.bytes()
            .filter_map(|b| char::from(b).to_digit(16))
            .collect::<Vec<_>>()
    };
    let (mut sum, mut weight, mut nd0) = (0.0_f64, 1.0_f64, -4_i64);
    for d in digits(int).into_iter().skip_while(|&d| d == 0) {
        sum += weight * f64::from(d);
        nd0 += 4;
        weight /= 16.0;
    }
    let mut frac = digits(frac).into_iter().peekable();
    if nd0 < 0 {
        while frac.next_if_eq(&0).is_some() {
            nd0 -= 4;
        }
    }
    for d in frac {
        sum += weight * f64::from(d);
        weight /= 16.0;
        if weight == 0.0 {
            break;
        }
    }
    let sign = if exponent.starts_with('-') { -1 } else { 1 };
    let mut power = 0_i64;
    for b in exponent.bytes().filter(u8::is_ascii_digit) {
        power = power * 10 + i64::from(b - b'0');
        if power + sign * nd0 > 2095 {
            break;
        }
    }
    ldexp(sum, nd0 + power * sign)
}

fn ldexp(mut x: f64, mut n: i64) -> f64 {
    let huge = f64::from_bits(0x7FE0_0000_0000_0000);
    let tiny = f64::from_bits(0x0010_0000_0000_0000) * f64::from_bits(0x4340_0000_0000_0000);
    if n > 1023 {
        x *= huge;
        n -= 1023;
        if n > 1023 {
            x *= huge;
            n = (n - 1023).min(1023);
        }
    } else if n < -1022 {
        x *= tiny;
        n += 1022 - 53;
        if n < -1022 {
            x *= tiny;
            n = (n + 1022 - 53).max(-1022);
        }
    }
    x * f64::from_bits(u64::try_from(0x3FF + n).unwrap_or(0) << 52)
}

const JAVA_TEN_POWER_LIMIT: i64 = 536_870_920;

fn long_end(text: &str) -> Option<(i64, i64)> {
    let text = text.trim_matches(RUBY_SPACE);
    if let Ok(n) = text.parse::<i64>() {
        return Some((n, n));
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (unsigned, 0),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = || int.bytes().chain(frac.bytes());
    if int.len() + frac.len() == 0 || !digits().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let lead = digits().take_while(|&b| b == b'0').count();
    let scale = i64::try_from(frac.len()).ok()? - i64::from(exponent);
    let zero = lead == int.len() + frac.len();
    if i32::try_from(scale).is_err() || (!zero && scale >= JAVA_TEN_POWER_LIMIT) {
        return None;
    }
    let point = i64::try_from(int.len()).ok()? - i64::try_from(lead).ok()? + i64::from(exponent);
    if point > 19 && lead < int.len() + frac.len() {
        return None;
    }
    let magnitude = digits()
        .skip(lead)
        .chain(std::iter::repeat(b'0'))
        .take(usize::try_from(point.clamp(0, 19)).ok()?)
        .fold(0_u64, |m, b| m * 10 + u64::from(b - b'0'));
    let truncated = if text.starts_with('-') {
        0_i64.checked_sub_unsigned(magnitude)?
    } else {
        i64::try_from(magnitude).ok()?
    };
    let value: f64 = text.parse().ok()?;
    let fraction = value.fract() != 0.0;
    Some((
        truncated.saturating_add(i64::from(fraction && value > 0.0)),
        truncated.saturating_sub(i64::from(fraction && value < 0.0)),
    ))
}

pub(crate) fn tokens(text: &str) -> impl Iterator<Item = &str> {
    token_spans(text).map(|span| &text[span])
}

fn token_spans(text: &str) -> impl Iterator<Item = Range<usize>> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let rest = &text[at..];
        let trimmed = rest.trim_start();
        at += rest.len() - trimmed.len();
        if trimmed.is_empty() {
            return None;
        }
        let mut quoted = false;
        let end = trimmed
            .char_indices()
            .find(|&(_, c)| {
                if c == '"' {
                    quoted = !quoted;
                }
                c.is_whitespace() && !quoted
            })
            .map_or(trimmed.len(), |(i, _)| i);
        let span = at..at + end;
        at = span.end;
        Some(span)
    })
}

fn unquote(value: &str) -> &str {
    value.trim_matches('"')
}

fn is_ascii_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r')
}

fn numbers_in(text: &str, spans: &[Range<usize>]) -> Vec<i64> {
    let bytes = text.as_bytes();
    let space = |b: &u8| is_ascii_space(char::from(*b));
    let mut numbers = Vec::new();
    let mut read = 0;
    for span in spans {
        if span.end <= read {
            continue;
        }
        let start = span.start.max(read);
        let from = bytes[read..start]
            .iter()
            .rposition(space)
            .map_or(read, |i| read + i + 1);
        let to = bytes[span.end..]
            .iter()
            .position(space)
            .map_or(bytes.len(), |i| span.end + i);
        numbers.extend(bytes[from..to].split(space).filter_map(issue_number));
        read = to;
    }
    numbers.sort_unstable();
    numbers.dedup();
    numbers
}

fn issue_number(word: &[u8]) -> Option<i64> {
    let word = word.strip_prefix(b"\"").unwrap_or(word);
    let word = word.strip_suffix(b"\"").unwrap_or(word);
    let digits = word.strip_prefix(b"#").unwrap_or(word);
    if digits.starts_with(b"0") || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

fn list(value: &str) -> impl Iterator<Item = &str> {
    value.split(',').map(unquote).filter(|v| !v.is_empty())
}

static LANGUAGES: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| {
    include_str!("languages.tsv")
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .collect()
});

fn language(value: &str) -> Option<&'static str> {
    LANGUAGES
        .get(list(value).next()?.to_lowercase().as_str())
        .copied()
}

fn bounds<T: Copy>(
    value: &str,
    ordered: bool,
    parse: impl Fn(&str) -> Option<(T, T)>,
    after: impl Fn(T) -> T,
    before: impl Fn(T) -> T,
) -> Option<Bounds<T>> {
    let side = |text: &str| -> Option<Option<(T, T)>> {
        if text == "*" {
            Some(None)
        } else {
            parse(text).map(Some)
        }
    };
    let operand = |v: &str| parse(word(v.trim_start_matches(RUBY_SPACE)));
    let (low, high) = if let Some(v) = value.strip_prefix(">=") {
        (operand(v)?.0.into(), None)
    } else if let Some(v) = value.strip_prefix("<=") {
        (None, operand(v)?.1.into())
    } else if let Some(v) = value.strip_prefix('>') {
        (Some(after(operand(v)?.1)), None)
    } else if let Some(v) = value.strip_prefix('<') {
        (None, Some(before(operand(v)?.0)))
    } else if let Some(ends) = range_ends(value) {
        let (a, b) = if ordered && backwards(ends) {
            (ends.1, ends.0)
        } else {
            ends
        };
        let (a, b) = (side(a)?, side(b)?);
        (a.map(|r| r.0), b.map(|r| r.1))
    } else {
        let (low, high) = parse(value)?;
        (Some(low), Some(high))
    };
    Some(Bounds { low, high })
}

fn count(value: &str, end: fn(&str) -> Option<(i64, i64)>) -> Option<Bounds<i64>> {
    if count_refusal(value).is_some() {
        return None;
    }
    bounds(
        value,
        false,
        end,
        |n: i64| n.saturating_add(1),
        |n: i64| n.saturating_sub(1),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Moment {
    Span(Timestamp, Timestamp),
    Unusable,
    Year(i64),
}

pub(crate) const YEARS: std::ops::RangeInclusive<i64> = 1970..=2970;

fn number(text: &str) -> Option<i64> {
    if text.bytes().all(|b| b.is_ascii_digit()) {
        text.parse().ok()
    } else {
        None
    }
}

fn moment(text: &str) -> Option<Moment> {
    let found = shape(text)?;
    let year = number(text.get(..4)?)?;
    Some(if YEARS.contains(&year) {
        found
    } else {
        Moment::Year(year)
    })
}

fn date_refusal(value: &str) -> Option<Refusal<'_>> {
    let refusal = |read: Option<Moment>, shown| match read {
        None => Some(Refusal::NotDate(shown)),
        Some(Moment::Year(year)) => Some(Refusal::Year(year, shown)),
        Some(_) => None,
    };
    let day = |end: &str| moment(end).filter(|_| end.len() >= 10);
    let unsigned = without_operator(value);
    let bare = operand(value);
    let Some((left, right)) = range_ends(bare).filter(|_| unsigned == value) else {
        return match bare.rsplit_once("..") {
            Some((left, right)) if left.is_empty() || right.is_empty() => {
                let end = if left.is_empty() { right } else { left };
                let year_alone = right.is_empty() && end.len() == 4 && number(end).is_some();
                if year_alone {
                    None
                } else {
                    refusal(day(end), bare)
                }
            }
            _ => refusal(loosely(bare), bare),
        };
    };
    let read = |end: &str| {
        if end == "*" {
            Some(Moment::Unusable)
        } else {
            loosely(end)
        }
    };
    let first = if left.contains("..") {
        left.split("..").find_map(|end| refusal(day(end), left))
    } else {
        refusal(read(left), left)
    };
    first.or_else(|| refusal(read(right), right))
}

const STRICT_LENGTHS: [usize; 6] = [4, 7, 10, 13, 16, 19];

fn strictly(text: &str) -> Option<Moment> {
    let plain = !STRICT_LENGTHS.contains(&text.chars().count())
        || text.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            10 => b == b'T',
            13 | 16 => b == b':',
            _ => b.is_ascii_digit(),
        });
    moment(text).filter(|_| plain)
}

fn loosely(text: &str) -> Option<Moment> {
    if let Some(found) = strictly(text) {
        return Some(found);
    }
    if STRICT_LENGTHS.contains(&text.chars().count()) {
        return None;
    }
    let in_years = |year| {
        if YEARS.contains(&year) {
            Moment::Unusable
        } else {
            Moment::Year(year)
        }
    };
    if text.len() == 8 && number(text).is_some() {
        real_day(&format!("{}-{}-{}", &text[..4], &text[4..6], &text[6..]))?;
        return Some(in_years(number(&text[..4])?));
    }
    let b = text.as_bytes();
    let dashed = |day: &[u8]| {
        day.iter().enumerate().all(|(i, &c)| match i {
            4 | 7 => c == b'-',
            _ => c.is_ascii_digit(),
        })
    };
    let at = (0..b.len().saturating_sub(9))
        .find(|&at| (at == 0 || !b[at - 1].is_ascii_digit()) && dashed(&b[at..at + 10]))?;
    real_day(&text[at..at + 10])?;
    match &b[at + 10..] {
        [b'0'..=b'9' | b'+' | b'-', ..] | [b't', b'0'..=b'9', ..] => return None,
        [b'T', b'0'..=b'9' | b'+' | b'-', ..] => {
            shape(&text[at..])?;
        }
        _ => {}
    }
    Some(in_years(number(&text[at..at + 4])?))
}

fn shape(text: &str) -> Option<Moment> {
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let first = |y: u32, m: u32| Timestamp::parse(&format!("{y:04}-{m:02}-01T00:00:00Z")).ok();
    let last = |y: u32, m: u32| {
        let next = if m == 12 { None } else { first(y, m + 1) };
        next.map_or_else(
            || first(y, 12).map(|t| t.plus_seconds(31 * 86_400 - 1)),
            |t| Some(t.plus_seconds(-1)),
        )
    };
    match text.split_once('-') {
        None if text.len() == 4 && digits(text) => {
            let year = text.parse().ok()?;
            return Some(Moment::Span(first(year, 1)?, last(year, 12)?));
        }
        Some((year, month)) if text.len() == 7 && digits(year) && digits(month) => {
            let (year, month): (u32, u32) = (year.parse().ok()?, month.parse().ok()?);
            return Some(Moment::Span(first(year, month)?, last(year, month)?));
        }
        _ => {}
    }
    let start = real_day(text.get(..10)?)?;
    let Some(time) = text.get(10..)?.strip_prefix('T') else {
        return (text.len() == 10).then_some(Moment::Span(start, start.plus_seconds(86_399)));
    };
    let (hour, mut rest) = field(time, 24)?;
    let (mut at, mut width) = (hour * 3600, 3600);
    if let Some(after) = rest.strip_prefix(':') {
        let (minute, after) = field(after, 59)?;
        (at, width, rest) = (at + minute * 60, 60, after);
        if let Some(after) = rest.strip_prefix(':') {
            let (second, after) = field(after, 59)?;
            (at, width, rest) = (at + second, 1, after);
        }
    }
    let mut usable = hour < 24;
    let mut between = false;
    if width == 1
        && let Some(after) = rest.strip_prefix('.')
    {
        let count = after.bytes().take_while(u8::is_ascii_digit).count();
        usable &= (1..=9).contains(&count);
        between = after[..count.min(MILLIS)].bytes().any(|b| b != b'0');
        rest = &after[count..];
    } else if let Some(after) = rest.strip_prefix('.') {
        let count = after.bytes().take_while(u8::is_ascii_digit).count();
        if count == 1 && matches!(&after[count..], "Z" | "z") {
            return None;
        }
    }
    if rest.starts_with(':') {
        return None;
    }
    match zone(rest) {
        Some(offset) if usable => {
            let at = start.plus_seconds(at - offset);
            Some(if between {
                Moment::Span(at.plus_seconds(1), at)
            } else {
                Moment::Span(at, at.plus_seconds(width - 1))
            })
        }
        _ => Some(Moment::Unusable),
    }
}

const MILLIS: usize = 3;

fn field(text: &str, max: i64) -> Option<(i64, &str)> {
    let value = number(text.get(..2)?)?;
    (value <= max).then_some((value, text.get(2..)?))
}

fn zone(text: &str) -> Option<i64> {
    if text.is_empty() || text == "Z" {
        return Some(0);
    }
    let sign = match text.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let body = &text[1..];
    let (hours, minutes) = match body.len() {
        2 => (body, "00"),
        4 => (body.get(..2)?, body.get(2..)?),
        5 if body.as_bytes().get(2) == Some(&b':') => (body.get(..2)?, body.get(3..)?),
        _ => return None,
    };
    let (hours, minutes) = (number(hours)?, number(minutes)?);
    (minutes < 60 && hours * 60 + minutes <= MAX_OFFSET_MINUTES)
        .then_some(sign * (hours * 3600 + minutes * 60))
}

const MAX_OFFSET_MINUTES: i64 = 18 * 60;

fn real_day(text: &str) -> Option<Timestamp> {
    let b = text.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let start = Timestamp::parse(&format!("{text}T00:00:00Z")).ok()?;
    let day = (
        number(&text[..4])?,
        number(&text[5..7])?,
        number(&text[8..])?,
    );
    (civil_from_days(start.unix().div_euclid(86_400)) == day).then_some(start)
}

fn date(value: &str) -> Option<Bounds<Timestamp>> {
    let usable = |text: &str| match strictly(text.trim_matches(RUBY_SPACE))? {
        Moment::Span(low, high) => Some((low, high)),
        Moment::Unusable | Moment::Year(_) => None,
    };
    bounds(
        value,
        true,
        usable,
        |t| t.plus_seconds(1),
        |t| t.plus_seconds(-1),
    )
}

pub(crate) fn sort_key(value: &str) -> Option<(SortKey, bool)> {
    let lower = value.to_ascii_lowercase();
    let (field, ascending) = if let Some(f) = lower.strip_suffix("-asc") {
        (f, true)
    } else {
        (lower.strip_suffix("-desc").unwrap_or(&lower), false)
    };
    let key = match field {
        "created" => SortKey::Created,
        "updated" => SortKey::Updated,
        "comments" => SortKey::Comments,
        "interactions" => SortKey::Interactions,
        "reactions" => SortKey::Reactions(None),
        "reactions-+1" => SortKey::Reactions(Some(ReactionContent::ThumbsUp)),
        "reactions--1" => SortKey::Reactions(Some(ReactionContent::ThumbsDown)),
        "reactions-smile" => SortKey::Reactions(Some(ReactionContent::Laugh)),
        "reactions-thinking_face" => SortKey::Reactions(Some(ReactionContent::Confused)),
        "reactions-heart" => SortKey::Reactions(Some(ReactionContent::Heart)),
        "reactions-tada" => SortKey::Reactions(Some(ReactionContent::Hooray)),
        "reactions-rocket" => SortKey::Reactions(Some(ReactionContent::Rocket)),
        "reactions-eyes" => SortKey::Reactions(Some(ReactionContent::Eyes)),
        _ => return None,
    };
    Some((key, ascending))
}

fn is(value: &str) -> Option<Is> {
    Some(match value.to_ascii_lowercase().as_str() {
        "pr" => Is::Pull,
        "issue" => Is::Issue,
        "open" => Is::Open,
        "closed" => Is::Closed,
        "merged" => Is::Merged,
        "unmerged" => Is::Unmerged,
        "draft" => Is::Draft,
        "locked" => Is::Locked,
        "unlocked" => Is::Unlocked,
        "public" => Is::Public,
        "private" => Is::Private,
        "queued" => Is::Queued,
        "archived" => Is::Archived,
        _ => return None,
    })
}

fn is_state(value: &str) -> Option<Is> {
    is(value).or_else(|| {
        value
            .eq_ignore_ascii_case("pull-request")
            .then_some(Is::Pull)
    })
}

fn rest_value<'q>(key: &str, value: &'q str) -> Option<&'q str> {
    match key {
        "state" | "status" | "linked" if value.bytes().any(|b| b.is_ascii_uppercase()) => None,
        "reason" if value == "completed" => Some(value),
        "reason" => match value.to_ascii_lowercase().replace([' ', '-'], "_").as_str() {
            "not_planned" => Some("not_planned"),
            "duplicate" => Some("duplicate"),
            "reopened" => Some("reopened"),
            _ => None,
        },
        _ => Some(value),
    }
}

#[expect(
    clippy::option_option,
    reason = "none is a status that GitHub does not know, and some none one that no item has"
)]
fn issue_status(value: &str) -> Option<Option<Filter<'static>>> {
    Some(Some(match value.to_ascii_lowercase().as_str() {
        "done" => Filter::Reason(StateReason::Completed),
        "not planned" => Filter::Reason(StateReason::NotPlanned),
        "duplicate" => Filter::Reason(StateReason::Duplicate),
        "in progress" => Filter::InProgress,
        "backlog" | "todo" | "in review" | "in_progress" | "cancelled" => return Some(None),
        _ => return None,
    }))
}

fn rest_commit_state(value: &str) -> Option<Status> {
    match rest_value("status", value).and_then(|v| Query::qualifier("status", v, false)) {
        Some(Parsed::Filter(Filter::Status(state))) => Some(state),
        _ => None,
    }
}

fn commit_state(value: &str) -> bool {
    ["pending", "success", "failure", "error", "expected"]
        .iter()
        .any(|state| value.eq_ignore_ascii_case(state))
}

fn boolean(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn person(key: &str) -> Option<Person> {
    Some(match key {
        "author" => Person::Author,
        "assignee" => Person::Assignee,
        "mentions" => Person::Mentions,
        "commenter" => Person::Commenter,
        "involves" => Person::Involves,
        "reviewed-by" => Person::ReviewedBy,
        "review-requested" => Person::ReviewRequested,
        "user-review-requested" => Person::UserReviewRequested,
        "team-review-requested-user" => Person::TeamReviewRequestedUser,
        "review-involves" => Person::ReviewInvolves,
        _ => return None,
    })
}

enum Parsed<'q> {
    Filter(Filter<'q>),
    Positive(Filter<'q>),
    In(Scope),
    Sort(&'q str),
    Ignored,
}

enum Leaf<'q> {
    Node(Option<Node<'q>>),
    NoOperand,
    NoWord,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Occur {
    Must,
    Should,
    Not,
}

enum Piece<'q> {
    Conj(Occur),
    Not,
    Clause(Option<Node<'q>>, bool),
    EmptyGroup,
}

fn plain(word: &str) -> bool {
    !word.contains('"')
}

fn add_clause<'q>(
    clauses: &mut Vec<(Occur, Node<'q>)>,
    conj: Option<Occur>,
    not: bool,
    node: Option<Node<'q>>,
) {
    if let (Some(conj), Some((last, _))) = (conj, clauses.last_mut())
        && *last != Occur::Not
    {
        *last = conj;
    }
    let Some(node) = node else {
        return;
    };
    let occur = match (not, &node, conj) {
        (true, ..) | (_, Node::Filter { negated: true, .. }, _) => Occur::Not,
        (_, _, Some(Occur::Should)) => Occur::Should,
        _ => Occur::Must,
    };
    clauses.push((occur, node));
}

fn one_field_runs(pieces: Vec<Piece<'_>>) -> Vec<Piece<'_>> {
    let word = |piece: Option<&Piece<'_>>| {
        matches!(
            piece,
            Some(Piece::Clause(Some(Node::Term { negated: false, .. }), true))
        )
    };
    let joined = |piece: Option<&Piece<'_>>| matches!(piece, Some(Piece::Conj(_)));
    let past_empty_groups = |mut at: usize| {
        while matches!(pieces.get(at), Some(Piece::EmptyGroup)) {
            at += 1;
        }
        at
    };
    if !pieces
        .iter()
        .any(|piece| matches!(piece, Piece::Conj(_) | Piece::Not))
    {
        return pieces;
    }
    let mut runs = Vec::new();
    let mut at = 0;
    while at < pieces.len() {
        let mut end = at + 1;
        let starts = at == 0
            || matches!(
                pieces.get(at - 1),
                Some(Piece::Clause(..) | Piece::EmptyGroup)
            );
        if starts && word(pieces.get(at)) {
            loop {
                let next = past_empty_groups(end);
                if !word(pieces.get(next)) || joined(pieces.get(next + 1)) {
                    break;
                }
                end = next + 1;
            }
        }
        if end - at > 1 {
            runs.push(at..end);
        }
        at = end;
    }
    let mut runs = runs.into_iter().peekable();
    let mut words = Vec::new();
    let mut out = Vec::with_capacity(pieces.len());
    for (at, piece) in pieces.into_iter().enumerate() {
        let Some(run) = runs.peek().filter(|run| run.contains(&at)) else {
            out.push(piece);
            continue;
        };
        let end = run.end;
        if let Piece::Clause(Some(Node::Term { term, .. }), _) = piece {
            words.push(term);
        }
        if at + 1 == end {
            out.push(Piece::Clause(
                Some(Node::OneField(std::mem::take(&mut words))),
                false,
            ));
            runs.next();
        }
    }
    out
}

struct Parser<'q> {
    q: Query<'q>,
    toks: Vec<Tok<'q>>,
    read: Vec<Option<Parsed<'q>>>,
    scoped: bool,
    slots: Slots<'q>,
    text: (usize, usize),
    wordless: bool,
}

#[derive(Default)]
struct Slots<'q> {
    is_state: Option<Is>,
    states: Vec<Is>,
    not_states: Vec<Is>,
    unknown_states: BTreeSet<&'q str>,
    not_unknown_states: BTreeSet<&'q str>,
    commit_states: BTreeSet<&'q str>,
    not_commit_states: BTreeSet<&'q str>,
    is_kind: Option<Is>,
    type_kind: Option<Is>,
    merge: Option<Is>,
    not_merge: Option<Is>,
    visibility: Option<Is>,
    lock: Option<Is>,
    is_draft: bool,
    not_is_draft: bool,
    drafts: Vec<bool>,
    not_drafts: Vec<bool>,
    is_archived: bool,
    archived: Option<bool>,
    not_archived: Option<bool>,
    reason: Option<Reason>,
    not_reason: Option<Reason>,
    review: Option<Reviewed>,
    not_reviews: Vec<Review>,
    statuses: Option<Vec<Filter<'static>>>,
    linked: Vec<(bool, Option<Is>)>,
    unknown_types: Vec<&'q str>,
    held: Vec<(&'q str, &'q str, Filter<'q>)>,
    cancels: Option<HashSet<String>>,
    range_refusal: Option<(usize, Refusal<'q>)>,
}

type Refused = for<'v> fn(&'v str) -> Option<Refusal<'v>>;

const RANGES: [(&str, Refused); 7] = [
    ("created", date_refusal),
    ("updated", date_refusal),
    ("merged", date_refusal),
    ("closed", date_refusal),
    ("comments", count_refusal),
    ("reactions", count_refusal),
    ("interactions", count_refusal),
];

fn push_new(list: &mut Vec<Is>, value: Is) {
    if !list.contains(&value) {
        list.push(value);
    }
}

fn cancellable(filter: &Filter<'_>) -> bool {
    matches!(
        filter,
        Filter::Person(
            Person::Author
                | Person::Assignee
                | Person::Mentions
                | Person::Commenter
                | Person::Involves
                | Person::ReviewedBy
                | Person::ReviewInvolves,
            _,
        ) | Filter::Label(_)
            | Filter::Language(_)
            | Filter::Head(_)
            | Filter::Base(_)
            | Filter::Count(..)
            | Filter::Date(..)
    )
}

fn cancel_keys<'a>(
    key: &'a str,
    value: &'a str,
    filter: &'a Filter<'_>,
) -> impl Iterator<Item = String> + 'a {
    let values: Vec<String> = match filter {
        Filter::Person(_, v) | Filter::Head(v) | Filter::Base(v) => vec![v.to_ascii_lowercase()],
        Filter::Label(values) => values.iter().map(|v| v.to_ascii_lowercase()).collect(),
        Filter::Language(name) => vec![(*name).to_owned()],
        Filter::Count(..) => vec![unspaced(value, false)],
        Filter::Date(..) => vec![unspaced(value, true)],
        _ => vec![value.to_owned()],
    };
    values.into_iter().map(move |v| format!("{key}:{v}"))
}

fn unspaced(value: &str, ordered: bool) -> String {
    let unsigned = without_operator(value);
    let operator = value.strip_suffix(unsigned).unwrap_or_default();
    match range_ends(unsigned) {
        Some((low, high)) if operator.is_empty() && ordered && backwards((low, high)) => {
            format!("{high} .. {low}")
        }
        Some((low, high)) if operator.is_empty() => format!("{low} .. {high}"),
        _ => format!("{operator}{}", operand(value)),
    }
}

#[derive(Clone, Copy)]
enum Reviewed {
    Known(Review),
    Unknown,
}

#[derive(Clone, Copy)]
enum Reason {
    Known(StateReason),
    Unknown,
}

impl<'q> Slots<'q> {
    fn take<'p>(&mut self, parsed: Parsed<'p>, key: &str, negated: bool) -> Option<Parsed<'p>> {
        match parsed {
            Parsed::Filter(Filter::Is(v @ (Is::Public | Is::Private))) => self.visibility = Some(v),
            Parsed::Filter(Filter::Is(v @ (Is::Locked | Is::Unlocked))) => self.lock = Some(v),
            Parsed::Filter(Filter::Is(Is::Draft)) => self.is_draft = true,
            Parsed::Positive(Filter::Draft(false)) => self.not_is_draft = true,
            Parsed::Filter(Filter::Draft(v)) if negated => self.not_drafts.push(v),
            Parsed::Filter(Filter::Draft(v)) => self.drafts.push(v),
            Parsed::Filter(Filter::Is(Is::Archived)) => self.is_archived = true,
            Parsed::Filter(Filter::Archived(v)) if negated => {
                self.not_archived.get_or_insert(v);
            }
            Parsed::Filter(Filter::Archived(v)) => {
                self.archived.get_or_insert(v);
            }
            Parsed::Filter(Filter::Reason(v)) => self.reason_of(Reason::Known(v), negated),
            Parsed::Filter(Filter::Review(v)) if negated => self.not_reviews.push(v),
            Parsed::Filter(Filter::Review(v)) => self.review = Some(Reviewed::Known(v)),
            Parsed::Filter(Filter::Is(v @ (Is::Open | Is::Closed | Is::Pull | Is::Issue))) => {
                let by_is = key.eq_ignore_ascii_case("is");
                let state = matches!(v, Is::Open | Is::Closed);
                match (state, by_is, negated) {
                    (true, false, true) => push_new(&mut self.not_states, v),
                    (_, _, true) => {}
                    (true, true, false) => self.is_state = Some(v),
                    (true, false, false) => push_new(&mut self.states, v),
                    (false, true, false) => self.is_kind = Some(v),
                    (false, false, false) => self.type_kind = Some(v),
                }
            }
            Parsed::Filter(Filter::Is(v @ (Is::Merged | Is::Unmerged))) if negated => {
                self.not_merge = Some(v);
            }
            Parsed::Filter(Filter::Is(v @ (Is::Merged | Is::Unmerged))) => self.merge = Some(v),
            Parsed::Filter(Filter::LinkedPull) => self.linked.push((negated, Some(Is::Pull))),
            Parsed::Filter(Filter::LinkedIssue) => self.linked.push((negated, Some(Is::Issue))),
            parsed => return Some(parsed),
        }
        None
    }

    fn hold(
        &mut self,
        parsed: Parsed<'q>,
        key: &'q str,
        value: &'q str,
        negated: bool,
    ) -> Option<Parsed<'q>> {
        let Some(cancels) = self.cancels.as_mut() else {
            return Some(parsed);
        };
        match parsed {
            Parsed::Filter(filter)
                if !negated
                    && cancellable(&filter)
                    && !matches!(&filter, Filter::Label(values) if values.len() != 1) =>
            {
                self.held.push((key, value, filter));
                None
            }
            Parsed::Filter(filter) if negated && cancellable(&filter) => {
                cancels.extend(cancel_keys(key, value, &filter));
                Some(Parsed::Filter(filter))
            }
            parsed => Some(parsed),
        }
    }

    fn apply_held(&mut self, q: &mut Query<'q>) {
        let cancels = self.cancels.take().unwrap_or_default();
        for (key, value, filter) in std::mem::take(&mut self.held) {
            if cancels.is_empty() || !cancel_keys(key, value, &filter).all(|k| cancels.contains(&k))
            {
                q.add(false, filter);
            }
        }
    }

    fn apply_linked(&self, q: &mut Query<'q>) {
        if self.linked.is_empty() {
            return;
        }
        let known = |negated: bool| {
            self.linked
                .iter()
                .filter(move |&&(n, _)| n == negated)
                .filter_map(|&(_, kind)| kind)
        };
        let negated = known(false).next().is_none();
        let (Some(first), Some(chosen)) = (known(negated).next(), known(negated).next_back())
        else {
            q.refuse(Refusal::Linked);
            return;
        };
        let other = |kind: Is| {
            if kind == Is::Pull {
                Is::Issue
            } else {
                Is::Pull
            }
        };
        let conflict = match (self.is_kind, self.type_kind) {
            (Some(kind), _) | (None, Some(kind @ Is::Issue)) => kind == chosen,
            (None, Some(_)) => false,
            (None, None) => match self.unknown_types[..] {
                [] => other(first) == chosen,
                ["pull-request"] => chosen == Is::Pull,
                _ => false,
            },
        };
        if conflict {
            q.refuse(Refusal::LinkedType);
            return;
        }
        q.clauses.push(Clause {
            negated,
            any: vec![Filter::LinkedPull, Filter::LinkedIssue],
        });
        if self.is_kind.or(self.type_kind).is_none() && self.unknown_types.is_empty() {
            q.add(false, Filter::Is(other(chosen)));
        }
    }

    fn reason_of(&mut self, reason: Reason, negated: bool) {
        if negated {
            self.not_reason.get_or_insert(reason);
        } else {
            self.reason.get_or_insert(reason);
        }
    }

    fn apply_statuses(&mut self, q: &mut Query<'_>) {
        let mut statuses = self.statuses.take();
        if q.issue_status && !self.commit_states.is_empty() {
            statuses.get_or_insert_with(Vec::new);
        }
        for value in self.commit_states.difference(&self.not_commit_states) {
            let any = statuses.get_or_insert_with(Vec::new);
            any.extend(rest_commit_state(value).map(Filter::Status));
        }
        for state in self
            .not_commit_states
            .iter()
            .filter_map(|v| rest_commit_state(v))
        {
            q.add(true, Filter::Status(state));
        }
        match statuses {
            Some(any) if any.is_empty() => q.groups.push(Node::Any(Vec::new())),
            Some(any) => q.clauses.push(Clause {
                negated: false,
                any,
            }),
            None => {}
        }
    }

    fn refuse_range(&mut self, at: usize, refusal: Refusal<'q>) {
        if self.range_refusal.is_none_or(|(first, _)| at < first) {
            self.range_refusal = Some((at, refusal));
        }
    }

    fn apply(mut self, q: &mut Query<'q>) {
        if let Some((_, refusal)) = self.range_refusal {
            q.refuse(refusal);
        }
        self.apply_statuses(q);
        self.apply_held(q);
        self.apply_linked(q);
        match (self.reason, self.not_reason) {
            (Some(Reason::Known(v)), _) => q.add(false, Filter::Reason(v)),
            (Some(Reason::Unknown), _) => q.groups.push(Node::Any(Vec::new())),
            (None, Some(Reason::Known(v))) => q.add(true, Filter::Reason(v)),
            (None, _) => {}
        }
        match self.review {
            Some(Reviewed::Known(v)) => q.add(false, Filter::Review(v)),
            Some(Reviewed::Unknown) => q.groups.push(Node::Any(Vec::new())),
            None => {
                for v in self.not_reviews {
                    q.add(true, Filter::Review(v));
                }
            }
        }
        if let Some(v) = self.not_archived {
            q.add(true, Filter::Archived(v));
        } else if let Some(v) = self.archived {
            q.add(false, Filter::Archived(v));
        } else if self.is_archived {
            q.add(false, Filter::Is(Is::Archived));
        }
        if let Some(v) = self.not_merge {
            q.add(true, Filter::Is(v));
        } else if let Some(v) = self.merge {
            q.add(false, Filter::Is(v));
        }
        for v in self.visibility.into_iter().chain(self.lock) {
            q.add(false, Filter::Is(v));
        }
        if self.not_is_draft {
            q.add(false, Filter::Draft(false));
        } else if self.is_draft {
            q.add(false, Filter::Is(Is::Draft));
        } else {
            let kept: Vec<Filter<'_>> = [true, false]
                .into_iter()
                .filter(|v| self.drafts.contains(v) && !self.not_drafts.contains(v))
                .map(Filter::Draft)
                .collect();
            if kept.is_empty() {
                for v in [true, false]
                    .into_iter()
                    .filter(|v| self.not_drafts.contains(v))
                {
                    q.add(true, Filter::Draft(v));
                }
            } else {
                q.clauses.push(Clause {
                    negated: false,
                    any: kept,
                });
            }
        }
        q.is_kind = self.is_kind.is_some();
        if let Some(kind) = self.is_kind.or(self.type_kind) {
            q.add(false, Filter::Is(kind));
        }
        if let Some(state) = self.is_state {
            q.add(false, Filter::Is(state));
            return;
        }
        let unknown = !self.unknown_states.is_subset(&self.not_unknown_states);
        if unknown && self.states.iter().all(|s| self.not_states.contains(s)) {
            q.groups.push(Node::Any(Vec::new()));
            return;
        }
        let allowed: Vec<Is> = [Is::Open, Is::Closed]
            .into_iter()
            .filter(|s| {
                if self.not_states.is_empty() {
                    self.states.contains(s)
                } else {
                    !self.not_states.contains(s)
                }
            })
            .collect();
        match allowed[..] {
            [] if !self.not_states.is_empty() => q.groups.push(Node::Any(Vec::new())),
            [state] => q.add(false, Filter::Is(state)),
            _ => {}
        }
    }
}

impl<'q> Parser<'q> {
    fn new() -> Parser<'q> {
        Parser {
            q: Query {
                repos: Vec::new(),
                dropped_repos: Vec::new(),
                owners: Vec::new(),
                dropped_owners: Vec::new(),
                is_kind: false,
                issue_status: false,
                clauses: Vec::new(),
                joined: [None; 5],
                scope: Scope::default(),
                in_named: false,
                terms: Vec::new(),
                excluded: Vec::new(),
                optional: Vec::new(),
                groups: Vec::new(),
                lit: Vec::new(),
                sort: SortKey::BestMatch,
                ascending: false,
                then: Vec::new(),
                refusal: None,
                text_chars: 0,
                numbers: Vec::new(),
            },
            toks: Vec::new(),
            read: Vec::new(),
            scoped: false,
            slots: Slots::default(),
            text: (0, 0),
            wordless: false,
        }
    }

    fn finish(mut self) -> Query<'q> {
        let toks = paired_within(std::mem::take(&mut self.toks), DEPTH);
        let clauses = self.clauses(&toks);
        self.emit(clauses);
        if self.wordless && self.q.every_term().is_empty() {
            self.q.groups.push(Node::Any(Vec::new()));
        }
        let mut q = self.q;
        q.text_chars = self.text.0 + self.text.1.saturating_sub(1);
        if !self.scoped {
            q.scope = Scope {
                title: true,
                body: true,
                comments: true,
                ids: !q.in_named,
            };
        }
        q
    }

    fn clauses(&mut self, toks: &[Tok<'q>]) -> Vec<(Occur, Node<'q>)> {
        let pieces = self.pieces(toks);
        let mut clauses = Vec::new();
        let (mut conj, mut not) = (None, false);
        for piece in one_field_runs(pieces) {
            let node = match piece {
                Piece::Conj(occur) => {
                    conj = Some(occur);
                    continue;
                }
                Piece::Not => {
                    not = true;
                    continue;
                }
                Piece::Clause(node, _) => node,
                Piece::EmptyGroup => None,
            };
            add_clause(&mut clauses, conj.take(), std::mem::take(&mut not), node);
        }
        clauses
    }

    fn pieces(&mut self, toks: &[Tok<'q>]) -> Vec<Piece<'q>> {
        let mut pieces = Vec::new();
        let mut not = false;
        let mut opened: Vec<bool> = Vec::new();
        for &tok in toks {
            let piece = match tok {
                Tok::Open => {
                    opened.push(false);
                    continue;
                }
                Tok::Close => {
                    if opened.pop() == Some(true) {
                        if let Some(outer) = opened.last_mut() {
                            *outer = true;
                        }
                        continue;
                    }
                    self.no_word()
                }
                Tok::Word(op @ ("AND" | "OR" | "NOT"), parens, _) => {
                    self.parens(parens);
                    pieces.push(match op {
                        "NOT" => {
                            not = true;
                            Piece::Not
                        }
                        "OR" => Piece::Conj(Occur::Should),
                        _ => Piece::Conj(Occur::Must),
                    });
                    continue;
                }
                Tok::Word(word, parens, at) => match self.leaf(word, parens, at, not) {
                    Leaf::Node(node) => Piece::Clause(node, plain(word)),
                    Leaf::NoOperand => continue,
                    Leaf::NoWord => self.no_word(),
                },
                Tok::Text(word, parens) => match self.text_term(word, parens, not) {
                    Leaf::Node(node) => Piece::Clause(node, plain(word)),
                    Leaf::NoOperand => continue,
                    Leaf::NoWord => self.no_word(),
                },
            };
            if let Some(last) = opened.last_mut() {
                *last = true;
            }
            not = false;
            pieces.push(piece);
        }
        pieces
    }

    fn emit(&mut self, clauses: Vec<(Occur, Node<'q>)>) {
        let required = clauses
            .iter()
            .any(|(occur, node)| *occur == Occur::Must && !matches!(node, Node::Filter { .. }));
        let mut either = Vec::new();
        for (occur, node) in clauses {
            match (occur, node) {
                (Occur::Should, Node::Term { term, .. }) if required => self.q.optional.push(term),
                (Occur::Should, Node::OneField(words)) if required => self.q.optional.extend(words),
                (Occur::Should, _) if required => {}
                (Occur::Should, node) => either.push(node),
                (_, node) => self.flatten(node),
            }
        }
        match either.len() {
            0 => {}
            1 => either.into_iter().for_each(|node| self.flatten(node)),
            _ => self.q.groups.push(Node::Any(either)),
        }
    }

    fn leaf(&mut self, token: &'q str, parens: usize, at: usize, not: bool) -> Leaf<'q> {
        let (dash, bare) = negation(token);
        let negated = dash != not;
        let read = match self.read.get_mut(at) {
            Some(read) if parens == 0 => read.take(),
            _ => Query::read_qualifier(token),
        };
        let parsed = match read {
            Some(parsed @ (Parsed::In(_) | Parsed::Sort(..) | Parsed::Ignored)) => {
                self.parens(parens);
                self.qualifier_node(parsed, dash);
                return Leaf::NoOperand;
            }
            Some(parsed) if !not => Some(parsed),
            Some(_) => bare
                .split_once(':')
                .and_then(|(key, value)| Query::qualifier(key, unquote(value), negated)),
            None => None,
        };
        match parsed {
            Some(parsed) => {
                self.parens(parens);
                Leaf::Node(self.qualifier_node(parsed, negated))
            }
            None => self.text_term(token, parens, not),
        }
    }

    fn text_term(&mut self, token: &'q str, parens: usize, not: bool) -> Leaf<'q> {
        self.text.0 += token.chars().count() + parens;
        self.text.1 += 1;
        if !token.chars().any(char::is_alphanumeric) {
            if plain(token) {
                return Leaf::NoWord;
            }
            self.wordless |= !unquote(token).is_empty();
        }
        let node = term(token, not);
        if !not && node.is_some() {
            self.q.lit.push((unquote(token), !plain(token)));
        }
        Leaf::Node(node)
    }

    fn no_word(&mut self) -> Piece<'q> {
        self.wordless = true;
        Piece::EmptyGroup
    }

    fn parens(&mut self, parens: usize) {
        if parens > 0 {
            self.text.0 += parens;
            self.text.1 += 1;
        }
    }

    fn qualifier_node(&mut self, parsed: Parsed<'q>, negated: bool) -> Option<Node<'q>> {
        match parsed {
            Parsed::Filter(filter) => Some(Node::Filter { negated, filter }),
            Parsed::Positive(filter) => Some(Node::Filter {
                negated: false,
                filter,
            }),
            Parsed::In(named) => {
                self.q.in_named = true;
                if named != Scope::default() {
                    self.scoped = true;
                    self.q.scope.title |= named.title;
                    self.q.scope.body |= named.body;
                    self.q.scope.comments |= named.comments;
                }
                None
            }
            Parsed::Sort(value) => {
                let keys = list(value).map(|key| key.trim_matches(RUBY_SPACE));
                for (key, ascending) in keys.filter_map(sort_key) {
                    if self.q.sort == SortKey::BestMatch {
                        (self.q.sort, self.q.ascending) = (key, ascending);
                    } else if key != self.q.sort && self.q.then.iter().all(|&(k, _)| k != key) {
                        self.q.then.push((key, ascending));
                    }
                }
                None
            }
            Parsed::Ignored => None,
        }
    }

    fn extracted(&mut self, token: &'q str) -> bool {
        let (negated, bare) = negation(token);
        let Some((key, value)) = bare.split_once(':') else {
            return false;
        };
        if key.bytes().any(|b| b.is_ascii_uppercase()) {
            return false;
        }
        let value = unquote(value);
        let value = if matches!(key, "draft" | "archived") || RANGES.iter().any(|&(r, _)| r == key)
        {
            value.trim_matches(RUBY_STRIP)
        } else {
            value
        };
        if key == "status" && commit_state(value) {
            if negated {
                self.slots.not_commit_states.insert(value);
            } else {
                self.slots.commit_states.insert(value);
            }
            return true;
        }
        match key {
            "project" => return self.refuse(Refusal::Project),
            "head" | "base" if value.chars().all(char::is_whitespace) => return true,
            _ => {}
        }
        let parsed = match rest_value(key, value).and_then(|v| Query::qualifier(key, v, negated)) {
            Some(parsed) => parsed,
            None => match self.unread(key, value, negated) {
                ControlFlow::Continue(parsed) => parsed,
                ControlFlow::Break(extracted) => return extracted,
            },
        };
        if let Some(node) = self
            .slots
            .hold(parsed, key, value, negated)
            .and_then(|parsed| self.slots.take(parsed, key, negated))
            .and_then(|parsed| self.qualifier_node(parsed, negated))
        {
            self.flatten(node);
        }
        true
    }

    fn unread(
        &mut self,
        key: &str,
        value: &'q str,
        negated: bool,
    ) -> ControlFlow<bool, Parsed<'q>> {
        match key {
            "draft" => return ControlFlow::Continue(Parsed::Filter(Filter::Draft(false))),
            "archived" => return ControlFlow::Continue(Parsed::Filter(Filter::Archived(false))),
            "reason" => self.slots.reason_of(Reason::Unknown, negated),
            "review" => {
                if !negated {
                    self.slots.review.get_or_insert(Reviewed::Unknown);
                }
            }
            "state" => {
                if negated {
                    self.slots.not_unknown_states.insert(value);
                } else {
                    self.slots.unknown_states.insert(value);
                }
            }
            "is" | "type" => {
                if !negated {
                    if key == "type" {
                        self.slots.unknown_types.push(value);
                    }
                    if key == "is" || !value.is_empty() {
                        self.q.groups.push(Node::Any(Vec::new()));
                    }
                }
            }
            "no" => {}
            "status" => {
                let Some(status) = issue_status(value) else {
                    return ControlFlow::Break(self.refuse(Refusal::Status));
                };
                self.q.issue_status = true;
                match (status, negated) {
                    (Some(filter), true) => self.q.add(true, filter),
                    (_, true) => {}
                    (status, false) => {
                        let any = self.slots.statuses.get_or_insert_with(Vec::new);
                        any.extend(status);
                    }
                }
            }
            "linked" => self.slots.linked.push((negated, None)),
            _ => {
                let Some((at, &(_, refused))) = RANGES
                    .iter()
                    .enumerate()
                    .find(|&(_, &(range, _))| range == key)
                else {
                    return ControlFlow::Break(false);
                };
                match refused(value) {
                    Some(refusal) => self.slots.refuse_range(at, refusal),
                    None => self.q.groups.push(Node::Any(Vec::new())),
                }
            }
        }
        ControlFlow::Break(true)
    }

    fn refuse(&mut self, refusal: Refusal<'q>) -> bool {
        self.q.refuse(refusal);
        true
    }

    fn flatten(&mut self, node: Node<'q>) {
        match node {
            Node::Term {
                negated: false,
                term,
            } => self.q.terms.push(term),
            Node::Term {
                negated: true,
                term,
            } => self.q.excluded.push(term),
            Node::Filter { negated, filter } => self.q.add(negated, filter),
            group => self.q.groups.push(group),
        }
    }
}

fn negation(token: &str) -> (bool, &str) {
    match token.strip_prefix('-') {
        Some(rest) if rest.contains(':') => (true, rest),
        _ => (false, token),
    }
}

fn term<'q>(token: &str, not: bool) -> Option<Node<'q>> {
    let text = unquote(token).to_owned();
    text.chars().any(char::is_alphanumeric).then(|| Node::Term {
        negated: not,
        term: Word {
            text,
            quoted: !plain(token),
        },
    })
}

impl<'q> Query<'q> {
    /// The query as GraphQL `search` reads it. Words, qualifiers and operators join as the
    /// Lucene query parser joins clauses with `AND` as the default, and parentheses group
    /// nothing: a word next to `OR` finds nothing more beside a required word, `AND` makes
    /// the word before it required, and `NOT` leaves out the next word. Once the text holds
    /// an operator, a run of words without one between them must stand in one field. An empty
    /// group inside a run does not end it, but an empty quoted text does. A word that starts
    /// with a parenthesis is text, also when it holds a qualifier. A scope, order or ignored
    /// qualifier is no operand, and an empty group or empty quoted text is one that drops
    /// out. A word of only punctuation reads as an empty group, and quoted as an empty quoted
    /// text that is no first word, but a text with no other word then finds nothing. The search
    /// finds nothing when an operator lacks a word on a side, also for `NOT`
    /// before `NOT`, or when the first word that is no qualifier starts with an empty quoted
    /// text and another such word follows, as REST `search/issues` does.
    pub(crate) fn parse(text: &'q str) -> Query<'q> {
        let mut parser = Parser::new();
        (parser.toks, parser.text) = toks(text);
        let (mut words, mut texts, mut spans) = (Vec::new(), Vec::new(), Vec::new());
        for span in token_spans(text) {
            let token = &text[span.clone()];
            let read = Query::read_qualifier(token);
            match &read {
                Some(Parsed::In(_) | Parsed::Sort(..) | Parsed::Ignored) => {}
                Some(_) => words.push(token),
                None => {
                    words.push(token);
                    texts.push(token);
                    spans.push(span);
                }
            }
            parser.read.push(read);
        }
        if !operators_join_words(&words) || empty_quote_leads(&texts) {
            parser.q.groups.push(Node::Any(Vec::new()));
        }
        let mut q = parser.finish();
        q.numbers = numbers_in(text, &spans);
        q
    }

    fn read_qualifier(token: &'q str) -> Option<Parsed<'q>> {
        let (negated, bare) = negation(token);
        bare.split_once(':')
            .and_then(|(key, value)| Self::qualifier(key, unquote(value), negated))
    }

    /// The query as REST `search/issues` reads it. A word that is a known qualifier, and does
    /// not start with a parenthesis, applies to the whole search wherever it stands, and `AND`,
    /// `OR` and `NOT` join only the words left. A qualifier name with a capital letter is no
    /// qualifier but text. A `state:` or `linked:` value with a capital letter is an unknown
    /// value. A `reason:` value is read in any case, with `-` or a space for `_`, except
    /// `completed`, which is read only in lower case. A `status:` value is a commit state, or
    /// one of the issue statuses `Done`, `Not planned`, `Duplicate` and `In progress`, read in
    /// any case, which find the items closed as completed and the closed pulls, the issues
    /// closed for that reason, and the open pulls, or `backlog`, `todo`, `in review`,
    /// `in_progress` and `cancelled`, read in any case, which only a stored issue status gives
    /// and so find nothing, as no item keeps one, and another value refuses the query. A
    /// commit state other than `pending`, `success` or `failure` in lower case finds nothing.
    /// The values of the `status:` qualifiers find any of their items, each negated one drops
    /// its items, and a negated commit state first drops each positive commit state of the same
    /// value in the same case unless the query names an issue status, while a negated issue
    /// status drops no positive one. [`Query::issue_status`] tells that the query names an
    /// issue status. The search finds nothing when an operator lacks a word on a side, also for
    /// `NOT` before `NOT`, when the first word left starts with an empty quoted text and another
    /// word follows, when an `is:` value or a `type:` value that is not empty is unknown, or when
    /// a `state:` value is unknown and neither `is:open` or `is:closed` nor a `state:` with a
    /// known value gives the state, where a negated `state:` first drops each `state:` of the
    /// same value in the same case. A count, date, `draft:` or `archived:` value reads without
    /// the NULs, spaces, tabs, line feeds, vertical tabs, form feeds and carriage returns around
    /// it, and without the same characters except NUL around each side of a `..` range and after
    /// a comparison operator. A count or date range is the first word without white space that
    /// `..` follows, with white space allowed beside the `..`, and the word after it: the first
    /// word is the longest one that leaves a word after the `..`, a third `.` right after the
    /// `..` joins it while a word still follows, and other text in the value is ignored, so
    /// `1 ... 5` and `x 1..5` read as `1..5` and `1... 5` as `1.` to `5`. After a comparison
    /// operator, a count or date is only the first word, and the rest of the value is ignored,
    /// so `>5 x` reads as `>5`. An operator with no word after it is no operator, so `>` reads
    /// as the value `>` and `>=` as `>` before `=`. A date range with an empty side is refused
    /// when white space separates its `..` from the other side. An unknown `draft:` or
    /// `archived:` value reads as `false`. A `user:` or `org:` login, and the owner and the name
    /// of a `repo:`, name an account or a repository without their trailing spaces. A `head:`
    /// or `base:` of only white space is ignored, and a `project:` refuses the query. The first
    /// negated `archived:` decides, else the first `archived:`, and either one replaces
    /// `is:archived`. The first `reason:` decides, also when its value is unknown, which finds
    /// nothing, else the first negated `reason:` with a known value. The last `review:` with a
    /// known value decides, else a `review:` with an unknown value, which finds nothing, else
    /// each negated one with a known value applies. The last
    /// `linked:` with the known value `pr` or `issue` applies, else the last negated one, and
    /// others are ignored, but with no known value the query is refused. It finds the items with a
    /// closing reference, or without one when negated, of the `is:` or `type:` kind, else of both
    /// kinds beside a positive `type:` with an unknown value, such as an empty one, else of the
    /// kind that its value does not name. The query is refused when that value names the `is:`
    /// kind, else the kind of the last positive `type:` with a known value if it is `issue`, else
    /// pulls if the only positive `type:` is `type:pull-request` in lower case, or, with no
    /// positive `type:`, the kind that the first `linked:` of its sign does not name. A negated
    /// `author:`, `assignee:`, `mentions:`, `commenter:`, `involves:`, `reviewed-by:`,
    /// `review-involves:`, `head:` or `base:` first drops each positive one of the same name and
    /// value in any case, a negated `label:` each positive `label:` of one value that it lists in
    /// any case, a negated `language:` each positive one of the same language, and a negated count
    /// or date qualifier each positive one of the same name and either the same text without the
    /// space around it, the same comparison operator and first word, or the same two sides of its
    /// range, where a date range whose first side sorts as text after its second counts with its
    /// sides swapped, as it also reads.
    pub(crate) fn parse_rest(text: &'q str) -> Query<'q> {
        let mut parser = Parser::new();
        if token_spans(text).any(|span| negation(&text[span]).0) {
            parser.slots.cancels = Some(HashSet::new());
        }
        let (mut left, mut spans) = (Vec::new(), Vec::new());
        for span in token_spans(text) {
            let token = &text[span.clone()];
            if !parser.extracted(token) {
                left.push(token);
                spans.push(span);
            }
        }
        if !left.is_empty() && left.iter().all(|w| is_operator(w)) {
            parser.q.refuse(Refusal::OnlyOperators);
        }
        if !operators_join_words(&left) || empty_quote_leads(&left) {
            parser.q.groups.push(Node::Any(Vec::new()));
        }
        let words: Vec<usize> = left
            .iter()
            .filter(|w| !is_operator(w))
            .map(|w| w.chars().count())
            .collect();
        let text_chars = words.iter().sum::<usize>() + words.len().saturating_sub(1);
        let numbers = numbers_in(text, &spans);
        for (at, token) in left.into_iter().enumerate() {
            if is_operator(token) {
                parser.toks.push(Tok::Word(token, 0, at));
            } else {
                push_toks(token, Tok::Text, &mut parser.toks);
            }
        }
        std::mem::take(&mut parser.slots).apply(&mut parser.q);
        let mut q = parser.finish();
        q.text_chars = text_chars;
        q.numbers = numbers;
        for clause in q.clauses.iter().filter(|c| c.negated) {
            match clause.any[..] {
                [Filter::Repo(name)] => q.dropped_repos.push(name),
                [Filter::Owner(login)] => q.dropped_owners.push(login),
                _ => {}
            }
        }
        q
    }

    fn refuse(&mut self, refusal: Refusal<'q>) {
        if self.refusal.is_none_or(|old| refusal.rank() < old.rank()) {
            self.refusal = Some(refusal);
        }
    }

    pub(crate) fn finds_nothing(&self) -> bool {
        self.groups
            .iter()
            .any(|group| matches!(group, Node::Any(nodes) if nodes.is_empty()))
    }

    pub(crate) fn wanted_terms(&self) -> Vec<&Word> {
        let mut out: Vec<&Word> = self.terms.iter().chain(&self.optional).collect();
        for group in &self.groups {
            group.every_term(&mut out);
        }
        out
    }

    pub(crate) fn every_term(&self) -> Vec<&Word> {
        let mut out: Vec<&Word> = self.terms.iter().chain(&self.excluded).collect();
        for group in &self.groups {
            group.every_term(&mut out);
        }
        out
    }

    /// Every qualifier filter of the query with whether it is negated, besides the repositories
    /// and owners that scope it.
    pub(crate) fn filters(&self) -> Vec<(bool, &Filter<'q>)> {
        let mut out: Vec<_> = self
            .clauses
            .iter()
            .flat_map(|c| c.any.iter().map(|f| (c.negated, f)))
            .collect();
        for group in &self.groups {
            group.filters(&mut out);
        }
        out
    }

    fn add(&mut self, negated: bool, filter: Filter<'q>) {
        match (negated, filter) {
            (false, Filter::Repo(name)) => self.repos.push(name),
            (false, Filter::Owner(login)) => self.owners.push(login),
            (negated, filter) => {
                let kind = filter.joined_kind().filter(|_| !negated);
                if let Some(clause) = kind
                    .and_then(|k| self.joined[k])
                    .and_then(|at| self.clauses.get_mut(at))
                {
                    clause.any.push(filter);
                } else {
                    if let Some(k) = kind {
                        self.joined[k] = Some(self.clauses.len());
                    }
                    self.clauses.push(Clause {
                        negated,
                        any: vec![filter],
                    });
                }
            }
        }
    }

    fn scope_in(value: &str) -> Parsed<'q> {
        let mut named = Scope::default();
        let mut listed = false;
        for field in list(value) {
            listed = true;
            match field.to_ascii_lowercase().as_str() {
                "title" => named.title = true,
                "body" => named.body = true,
                "comments" => named.comments = true,
                _ => {}
            }
        }
        if listed {
            Parsed::In(named)
        } else {
            Parsed::Ignored
        }
    }

    fn qualifier(key: &str, value: &'q str, negated: bool) -> Option<Parsed<'q>> {
        let key = key.to_ascii_lowercase();
        if let Some(role) = person(&key) {
            return Some(Parsed::Filter(Filter::Person(role, value)));
        }
        let filter = match key.as_str() {
            "repo" => Filter::Repo(value),
            "org" | "user" => Filter::Owner(value.trim_end_matches(' ')),
            "head" => Filter::Head(value),
            "base" => Filter::Base(value),
            "team" => Filter::Team(value),
            "team-review-requested" => Filter::TeamReviewRequested(value),
            "label" => Filter::Label(list(value).collect()),
            "milestone" => Filter::Milestone,
            "project" => Filter::Project,
            "language" => match language(value) {
                Some(name) => Filter::Language(name),
                None => return Some(Parsed::Ignored),
            },
            "comments" => Filter::Count(Count::Comments, count(value, int_end)?),
            "reactions" => Filter::Count(Count::Reactions, count(value, int_end)?),
            "interactions" => Filter::Count(Count::Interactions, count(value, long_end)?),
            "created" => Filter::Date(When::Created, date(value)?),
            "updated" => Filter::Date(When::Updated, date(value)?),
            "closed" => Filter::Date(When::Closed, date(value)?),
            "merged" => Filter::Date(When::Merged, date(value)?),
            "draft" => Filter::Draft(boolean(value)?),
            "archived" => Filter::Archived(boolean(value)?),
            "status" => Filter::Status(match value.to_ascii_lowercase().as_str() {
                "pending" => Status::Pending,
                "success" => Status::Success,
                "failure" => Status::Failure,
                _ => return None,
            }),
            "review" => Filter::Review(match value.to_ascii_lowercase().as_str() {
                "none" => Review::None,
                "required" => Review::Required,
                "approved" => Review::Approved,
                "changes_requested" => Review::ChangesRequested,
                _ => return None,
            }),
            "no" => {
                let missing = match value.to_ascii_lowercase().as_str() {
                    "label" => Missing::Label,
                    "assignee" => Missing::Assignee,
                    "milestone" => Missing::Milestone,
                    "project" => Missing::Project,
                    _ => return None,
                };
                if negated {
                    return Some(Parsed::Ignored);
                }
                Filter::Missing(missing)
            }
            "linked" => match value.to_ascii_lowercase().as_str() {
                "pr" => Filter::LinkedPull,
                "issue" => Filter::LinkedIssue,
                _ => return None,
            },
            "reason" => Filter::Reason(match value.to_ascii_lowercase().as_str() {
                "completed" => StateReason::Completed,
                "not planned" | "not_planned" => StateReason::NotPlanned,
                "duplicate" => StateReason::Duplicate,
                "reopened" => StateReason::Reopened,
                _ => return None,
            }),
            "is" => match (is_state(value)?, negated) {
                (v, false) | (v @ (Is::Merged | Is::Unmerged), true) => Filter::Is(v),
                (Is::Draft, true) => return Some(Parsed::Positive(Filter::Draft(false))),
                (_, true) => return Some(Parsed::Ignored),
            },
            "type" => match is(value)? {
                Is::Pull | Is::Issue if negated => return Some(Parsed::Ignored),
                v @ (Is::Pull | Is::Issue) => Filter::Is(v),
                _ => return None,
            },
            "state" => match is(value)? {
                v @ (Is::Open | Is::Closed) => Filter::Is(v),
                _ => return None,
            },
            "in" | "sort" if negated => return Some(Parsed::Ignored),
            "in" => return Some(Self::scope_in(value)),
            "sort" => return Some(Parsed::Sort(value)),
            _ => return None,
        };
        Some(Parsed::Filter(filter))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str, quoted: bool) -> Word {
        Word {
            text: text.to_owned(),
            quoted,
        }
    }

    #[test]
    fn a_rest_qualifier_name_with_a_capital_letter_is_a_word_of_text() {
        // Given qualifiers whose names hold a capital letter, which GitHub REST finds no issue
        // of `jquery/jquery` for, or which it searches all repositories for as text
        for text in [
            "SORT:created-asc",
            "Sort:created-asc",
            "IS:issue",
            "Is:issue",
            "REPO:jquery/jquery",
            "LABEL:bug",
            "State:closed",
            "LANGUAGE:javascript",
        ] {
            // When the text is read for REST
            let q = Query::parse_rest(text);

            // Then it scopes, filters and orders nothing, and searches for the word
            assert!(
                q.repos.is_empty() && q.clauses.is_empty() && !q.is_kind,
                "{text:?}"
            );
            assert_eq!(q.sort, SortKey::BestMatch, "{text:?}");
            assert_eq!(q.terms, [word(text, false)], "{text:?}");
        }
        let lower = Query::parse_rest("sort:created-asc");
        assert_eq!((lower.sort, lower.ascending), (SortKey::Created, true));
    }

    #[test]
    fn a_rest_value_that_github_reads_only_in_lower_case_finds_nothing_in_another_case() {
        // Given values that GitHub REST finds no issue or pull of `jquery/jquery` for, and
        // whose negation keeps every one, though their lower case forms or `status:failure`
        // find some
        for value in [
            "state:CLOSED",
            "state:Open",
            "reason:COMPLETED",
            "reason:Completed",
            "status:SUCCESS",
            "status:Failure",
            "status:error",
            "status:expected",
        ] {
            // When the value and its negation are read for REST
            let q = Query::parse_rest(value);
            let negated = format!("-{value}");
            let not = Query::parse_rest(&negated);

            // Then the value finds nothing, and its negation drops nothing
            assert_eq!(
                (q.finds_nothing(), q.clauses, q.refusal),
                (true, Vec::new(), None),
                "{value}"
            );
            assert_eq!(
                (not.groups, not.clauses, not.refusal),
                (Vec::new(), Vec::new(), None),
                "{value}"
            );
        }
    }

    #[test]
    fn a_rest_project_or_a_linked_or_status_value_that_github_does_not_know_refuses_the_query() {
        // Given values that GitHub REST answers with a validation error
        for (value, refusal) in [
            ("linked:PR", Refusal::Linked),
            ("linked:Pr", Refusal::Linked),
            ("linked:ISSUE", Refusal::Linked),
            ("-linked:PR", Refusal::Linked),
            ("linked:zzz", Refusal::Linked),
            ("-linked:zzz", Refusal::Linked),
            ("is:zzz linked:zzz", Refusal::Linked),
            ("linked:", Refusal::Linked),
            ("type: linked:zzz", Refusal::Linked),
            ("status:Zzz", Refusal::Status),
            ("project:zzz", Refusal::Project),
            ("project:jquery/1", Refusal::Project),
            ("project:jquery/jquery/1", Refusal::Project),
            ("-project:zzz", Refusal::Project),
            ("project:", Refusal::Project),
            ("-project:", Refusal::Project),
            ("project:\"\"", Refusal::Project),
        ] {
            // When the value is read for REST
            let q = Query::parse_rest(value);

            // Then the query is refused
            assert_eq!(q.refusal, Some(refusal), "{value}");
        }
        for text in [
            "linked:pr",
            "linked:pr linked:zzz",
            "linked:zzz linked:pr",
            "-linked:zzz linked:pr",
            "linked:zzz -linked:pr",
            "PROJECT:zzz",
        ] {
            assert_eq!(Query::parse_rest(text).refusal, None, "{text}");
        }
    }

    #[test]
    fn a_rest_query_with_several_refusals_keeps_the_one_that_github_answers() {
        // Given texts that GitHub REST refuses for more than one reason in `jquery/jquery`
        for (text, refusal) in [
            ("comments:>abc AND", Refusal::OnlyOperators),
            ("AND comments:>abc", Refusal::OnlyOperators),
            ("status:zzz AND", Refusal::OnlyOperators),
            ("linked:zzz AND", Refusal::OnlyOperators),
            ("linked:pr linked:issue AND", Refusal::OnlyOperators),
            ("status:zzz comments:>abc", Refusal::Status),
            ("comments:>abc status:zzz", Refusal::Status),
            ("comments:5..1 status:zzz", Refusal::Status),
            ("created:zzz status:zzz", Refusal::Status),
            ("created:1900-01-01 status:zzz", Refusal::Status),
            ("linked:zzz status:zzz", Refusal::Status),
            ("linked:zzz created:zzz", Refusal::NotDate("zzz")),
            (
                "linked:pr linked:issue comments:5..1",
                Refusal::Reversed("5", "1"),
            ),
            ("linked:zzz comments:>abc", Refusal::NotNumeric("abc")),
            ("comments:>abc linked:zzz", Refusal::NotNumeric("abc")),
            (
                "linked:pr linked:issue comments:>abc",
                Refusal::NotNumeric("abc"),
            ),
            (
                "comments:>abc linked:pr linked:issue",
                Refusal::NotNumeric("abc"),
            ),
            ("comments:>abc created:zzz", Refusal::NotDate("zzz")),
            ("comments:5..1 created:zzz", Refusal::NotDate("zzz")),
            (
                "comments:>abc created:1900-01-01",
                Refusal::Year(1900, "1900-01-01"),
            ),
            (
                "created:1900-01-01 created:zzz",
                Refusal::Year(1900, "1900-01-01"),
            ),
            ("created:zzz created:1900-01-01", Refusal::NotDate("zzz")),
            (
                "created:2010-01-01..2001-01-01 comments:>abc",
                Refusal::NotNumeric("abc"),
            ),
            ("project:zzz AND", Refusal::OnlyOperators),
            ("project:zzz status:zzz", Refusal::Status),
            ("comments:>abc project:zzz", Refusal::NotNumeric("abc")),
            ("project:zzz comments:>abc", Refusal::NotNumeric("abc")),
            ("project:zzz created:zzz", Refusal::NotDate("zzz")),
            ("project:zzz linked:zzz", Refusal::Project),
            ("project:zzz linked:pr linked:issue", Refusal::Project),
        ] {
            // When the text is read for REST
            let q = Query::parse_rest(text);

            // Then the refusal is the one that GitHub answers
            assert_eq!(q.refusal, Some(refusal), "{text}");
        }
        // Given the count and date qualifiers in the order in which GitHub REST answers the
        // first refused one for `jquery/jquery`, wherever each stands in the text
        let order = [
            ("created:aaa", Refusal::NotDate("aaa")),
            ("updated:bbb", Refusal::NotDate("bbb")),
            ("merged:ddd", Refusal::NotDate("ddd")),
            ("closed:ccc", Refusal::NotDate("ccc")),
            ("comments:>eee", Refusal::NotNumeric("eee")),
            ("reactions:>fff", Refusal::NotNumeric("fff")),
            ("interactions:>ggg", Refusal::NotNumeric("ggg")),
        ];
        for (at, &(earlier, refusal)) in order.iter().enumerate() {
            for (later, _) in &order[at + 1..] {
                for text in [format!("{later} {earlier}"), format!("{earlier} {later}")] {
                    assert_eq!(Query::parse_rest(&text).refusal, Some(refusal), "{text}");
                }
            }
        }
    }

    #[test]
    fn a_rest_linked_value_of_the_item_type_that_the_search_keeps_refuses_the_query() {
        // Given the `linked:` qualifiers that GitHub REST answers for `jquery/jquery` with a
        // validation error, where the kind kept is the `is:` kind, else that of the last
        // `type:` with a known value if it is `issue`, else pulls for one `type:pull-request`
        // alone, else with no `type:` the kind that the first `linked:` of the sign that
        // applies does not name, where an empty or unknown `is:` gives no kind and an empty
        // `type:` is a `type:`
        for text in [
            "type: type:issue linked:issue",
            "type: is:pr linked:pr",
            "is:zzz linked:pr linked:issue",
            "is: linked:pr linked:issue",
            "is:zzz type:pull-request linked:pr",
            "is:zzz type:issue linked:issue",
            "type:pull-request linked:pr",
            "type:pull-request -linked:pr",
            "type:pull-request linked:issue linked:pr",
            "type:pull-request -type:zzz linked:pr",
            "type:pr type:issue linked:issue",
            "type:issue type:issue linked:issue",
            "type:issue type:zzz linked:issue",
            "type:pull-request type:issue linked:issue",
            "type:issue -type:pr linked:issue",
            "type:Issue linked:issue",
            "is:pr linked:pr",
            "linked:pr is:pr",
            "is:pull-request linked:pr",
            "is:PR linked:pr",
            "is:pr -linked:pr",
            "is:issue -linked:issue",
            "is:issue linked:pr linked:issue",
            "type:issue linked:issue",
            "type:ISSUE linked:issue",
            "type:issue -linked:issue",
            "type:issue is:pr linked:pr",
            "linked:issue linked:pr",
            "linked:pr linked:issue",
            "-linked:pr -linked:issue",
            "-linked:issue -linked:pr",
        ] {
            // When the text is read for REST
            let q = Query::parse_rest(text);

            // Then the query is refused
            assert_eq!(q.refusal, Some(Refusal::LinkedType), "{text}");
        }
        // Given the ones that GitHub REST answers with results
        for text in [
            "type:pr linked:pr",
            "type:PR linked:pr",
            "type:pr -linked:pr",
            "type:pr linked:pr linked:issue",
            "type:pr linked:issue linked:pr",
            "type:pr -linked:issue -linked:pr",
            "type:pr is:issue linked:pr",
            "type:issue linked:issue linked:pr",
            "is:issue linked:issue linked:pr",
            "is:pr linked:issue",
            "is:pr is:issue linked:pr",
            "-is:pr linked:pr",
            "-type:issue linked:issue",
            "-linked:issue linked:pr",
            "linked:pr -linked:issue",
            "linked:pr linked:pr",
            "type:pull-request linked:issue",
            "type:PULL-REQUEST linked:pr",
            "type:pull_request linked:pr",
            "type:zzz linked:pr",
            "type:pull-request linked:pr linked:issue",
            "is:issue type:pull-request linked:pr",
            "type:pull-request type:pr linked:pr",
            "type:pr type:pull-request linked:pr",
            "-type:pull-request linked:pr",
            "type:issue type:pr linked:issue",
            "type:pull-request type:pull-request linked:pr",
            "type:issue type:pull-request linked:pr",
            "type:pull-request is:pr linked:issue",
            "type:zzz linked:issue linked:pr",
            "type:zzz linked:pr linked:issue",
            "type:pull-request type:pull-request linked:pr linked:issue",
            "type:pull-request type:zzz linked:pr",
            "type:zzz type:pr linked:pr",
            "type: linked:pr",
            "type: linked:issue",
            "type: -linked:pr",
            "type: type:pr linked:pr",
            "type:pr type: linked:pr",
            "type: type:issue linked:pr",
            "type: is:issue linked:pr",
            "type: type:pull-request linked:pr",
            "type:pull-request type: linked:pr",
            "type: type:zzz linked:pr",
            "type: linked:pr linked:issue",
            "type: linked:issue linked:pr",
            "type: type: linked:pr",
            "type:\"\" linked:pr",
            "-type: linked:pr",
            "is: linked:pr",
            "is: linked:issue",
            "-is: linked:pr",
            "is:zzz type: linked:pr",
        ] {
            assert_eq!(Query::parse_rest(text).refusal, None, "{text}");
        }
    }

    #[test]
    fn a_rest_reason_other_than_completed_is_read_in_any_case_and_with_any_word_join() {
        // Given `reason:` values that GitHub REST finds the same issues of `jquery/jquery`, or
        // of all repositories for `reopened`, for as the lower case value, and the negation of
        // one
        for (value, lower) in [
            ("reason:NOT_PLANNED", "reason:not_planned"),
            ("reason:Not_Planned", "reason:not_planned"),
            ("reason:\"NOT PLANNED\"", "reason:not_planned"),
            ("reason:not-planned", "reason:not_planned"),
            ("reason:DUPLICATE", "reason:duplicate"),
            ("reason:REOPENED", "reason:reopened"),
            ("-reason:NOT_PLANNED", "-reason:not_planned"),
        ] {
            // When both are read for REST
            let (q, want) = (Query::parse_rest(value), Query::parse_rest(lower));

            // Then they filter alike
            assert!(!want.clauses.is_empty(), "{lower}");
            assert_eq!(q.clauses, want.clauses, "{value}");
        }
    }

    #[test]
    fn a_number_that_a_non_breaking_space_joins_to_a_word_on_either_side_names_no_issue() {
        // Given numbers that a non-breaking space joins to a text word or a qualifier before
        // or after them, beside numbers between ASCII spaces
        for (text, expected) in [
            ("zzzzqqq\u{a0}14780 14781", &[14781][..]),
            ("14780\u{a0}zzzzqqq 14781", &[14781]),
            ("label:bug 14780 label:x\u{a0}14781", &[14780]),
            ("14781\u{a0}label:x 14780", &[14780]),
        ] {
            // When the text is read for GraphQL and for REST
            let (graphql, rest) = (Query::parse(text), Query::parse_rest(text));

            // Then only a number between ASCII spaces names an issue
            assert_eq!(graphql.numbers, expected, "{text:?}");
            assert_eq!(rest.numbers, expected, "{text:?}");
        }
    }

    #[test]
    fn parses_the_proposals_query_the_client_sends() {
        // Given the query internal/proposals/proposals.go:385 builds
        let text = "repo:octo-org/app is:pr head:prompts/proposal- sort:updated-desc";

        // When it is parsed
        let q = Query::parse(text);

        // Then every part is a qualifier and nothing is left as a term
        assert_eq!(q.repos, ["octo-org/app"]);
        assert_eq!(
            q.clauses,
            [
                Clause {
                    negated: false,
                    any: vec![Filter::Is(Is::Pull)]
                },
                Clause {
                    negated: false,
                    any: vec![Filter::Head("prompts/proposal-")]
                },
            ]
        );
        assert_eq!((q.sort, q.ascending), (SortKey::Updated, false));
        assert_eq!(q.terms, []);
        assert_eq!(
            q.scope,
            Scope {
                title: true,
                body: true,
                comments: true,
                ids: true
            }
        );
    }

    #[test]
    fn a_date_value_finds_nothing_or_names_the_first_bad_end_as_live_github_does() {
        use Refusal::{NotDate, Year};
        for (value, refusal) in [
            ("garbage..1969", Some(NotDate("garbage"))),
            ("1969..garbage", Some(Year(1969, "1969"))),
            ("2011-13-45..1969", Some(NotDate("2011-13-45"))),
            ("1969..2011-13-45", Some(Year(1969, "1969"))),
            ("garbage..9999", Some(NotDate("garbage"))),
            ("*..1969", Some(Year(1969, "1969"))),
            ("garbage..*", Some(NotDate("garbage"))),
            ("1969..", None),
            ("2011..", None),
            ("..2011", Some(NotDate("..2011"))),
            ("..1969", Some(NotDate("..1969"))),
            ("2011-05..", Some(NotDate("2011-05.."))),
            ("..2011-05", Some(NotDate("..2011-05"))),
            ("..1969-12-31", Some(Year(1969, "..1969-12-31"))),
            ("1969-12-31..", Some(Year(1969, "1969-12-31.."))),
            ("garbage..", Some(NotDate("garbage.."))),
            ("..garbage", Some(NotDate("..garbage"))),
            ("..x2011-05-10", Some(NotDate("..x2011-05-10"))),
            ("2011-05-09T10..", None),
            ("2011..2012..garbage", Some(NotDate("2011..2012"))),
            ("garbage..2011..2012", Some(NotDate("garbage..2011"))),
            ("1969..2011..2012", Some(NotDate("1969..2011"))),
            (
                "2011-05-09..garbage..2011-05-10",
                Some(NotDate("2011-05-09..garbage")),
            ),
            (
                "1969-12-31..2011-05-10..2011-05-11",
                Some(Year(1969, "1969-12-31..2011-05-10")),
            ),
            ("2011-05-09..2011-05-10..garbage", Some(NotDate("garbage"))),
            ("2011-05-09..2011-05-10..1969", Some(Year(1969, "1969"))),
            ("2011-05-09..2011-05-10..2011-05-11", None),
            ("x2011-05-10", None),
            ("2011-05-10x", None),
            ("2011-05-10Tx", None),
            ("20110510", None),
            ("x1969-12-31", Some(Year(1969, "x1969-12-31"))),
            ("x2011-13-45", Some(NotDate("x2011-13-45"))),
            ("2011/05/10", Some(NotDate("2011/05/10"))),
            ("2026-01-01+01:00", Some(NotDate("2026-01-01+01:00"))),
            ("2026-01-01t00:00:00", Some(NotDate("2026-01-01t00:00:00"))),
            ("x2011-05-10..2011-05-11", None),
            ("2011-05-09..x2011-05-11", None),
            ("2011-05-09T19.5Z", Some(NotDate("2011-05-09T19.5Z"))),
            ("2011-05-09T19:10.5Z", Some(NotDate("2011-05-09T19:10.5Z"))),
            ("2011-05-09T19.55Z", None),
            ("2011-05-09T19.55z", None),
            ("2011-05-09T19:10.55Z", None),
            ("2011-05-09T19.123456789Z", None),
            (">=2011..2012", Some(NotDate("2011..2012"))),
            (">2011..2012", Some(NotDate("2011..2012"))),
            ("<2011..x", Some(NotDate("2011..x"))),
            (">=x..2011", Some(NotDate("x..2011"))),
            (">=1969..2011", Some(NotDate("1969..2011"))),
            (">=..2011", Some(NotDate("..2011"))),
            (">=2011..", None),
            ("<=2011-05-09..2011-05-10", None),
            (">=2011-05-09..x", Some(NotDate("2011-05-09..x"))),
            (">=2011-05-09..\u{e9}", Some(NotDate("2011-05-09..\u{e9}"))),
            (">=2011-05-09..xx", None),
            (">=2011-05-09..2011", Some(NotDate("2011-05-09..2011"))),
            (">=2011-05-09T10:00..2011", None),
            (
                ">=2011-05-09..xxxxxxx",
                Some(NotDate("2011-05-09..xxxxxxx")),
            ),
            (">=2011-05-09..xxxxxxxxxx", None),
            (
                ">=2011-02-30..2011-05-09",
                Some(NotDate("2011-02-30..2011-05-09")),
            ),
            ("2011-05-09xxx", Some(NotDate("2011-05-09xxx"))),
            ("2011-05-09T20+01:00", Some(NotDate("2011-05-09T20+01:00"))),
            ("2011-05-09T1900Z", Some(NotDate("2011-05-09T1900Z"))),
            (
                ">=2011-05-09T20+01:00",
                Some(NotDate("2011-05-09T20+01:00")),
            ),
            (
                "2011-05-09..2011-05-09T20+01:00",
                Some(NotDate("2011-05-09T20+01:00")),
            ),
            ("2011-05-09T20+01:00..", None),
            ("2011-05-10Tx", None),
            ("2011-05-09..2011-05-10xxx", Some(NotDate("2011-05-10xxx"))),
        ] {
            // Given a created: value that is no usable date or range
            let text = format!("created:{value}");

            // When REST search parses it
            let q = Query::parse_rest(&text);

            // Then it gets the refusal that live searches of octocat/Hello-World gave, or
            // finds nothing where they answered 200 with no result
            assert_eq!(q.refusal, refusal, "{value}");
            if refusal.is_none() {
                assert_eq!(q.groups, [Node::Any(Vec::new())], "{value}");
            }
        }
    }

    #[test]
    fn a_date_value_with_white_space_or_a_nul_in_it_reads_as_live_github_does() {
        use Refusal::NotDate;
        for (value, refusal) in [
            ("\" \"", Some(NotDate(""))),
            ("\" zzz \"", Some(NotDate("zzz"))),
            ("\"zzz ..2020-01-01\"", Some(NotDate("zzz"))),
            ("\"2010-01-01\x00..2012-01-01\"", None),
            ("\">\x002012-01-01\"", None),
            ("\".. 2012-01-01\"", Some(NotDate(".. 2012-01-01"))),
            ("\"2012-01-01 ..\"", Some(NotDate("2012-01-01 .."))),
            ("\"2012 ..\"", Some(NotDate("2012 .."))),
            ("\"2012-01-01 ...\"", Some(NotDate("."))),
        ] {
            // Given a quoted created: value with white space or a NUL in it
            let text = format!("created:{value}");

            // When REST search parses it
            let q = Query::parse_rest(&text);

            // Then it gets the refusal that live searches of jquery/jquery gave, or finds
            // nothing where they answered 200 with no result
            assert_eq!(q.refusal, refusal, "{value}");
            if refusal.is_none() {
                assert_eq!(q.groups, [Node::Any(Vec::new())], "{value}");
            }
        }
    }

    #[test]
    fn a_count_or_date_after_an_operator_is_the_first_word_after_it() {
        for (text, read) in [
            ("comments:\">5 zzzqqq\"", "comments:>5"),
            ("comments:\">5\tzzz\"", "comments:>5"),
            ("created:\">2012-01-01 zzzqqq\"", "created:>2012-01-01"),
            ("created:\">2010-01-01 ..2012\"", "created:>2010-01-01"),
            ("created:\"> 2010-01-01 .. 2012\"", "created:>2010-01-01"),
            (
                "created:\">2012-01-01 ..2010-01-01\"",
                "created:>2012-01-01",
            ),
        ] {
            // When a count or date with more words after its operator and first word is read
            let (rest, graphql) = (Query::parse_rest(text), Query::parse(text));

            // Then REST and GraphQL read only the operator and the first word, as live
            // jquery/jquery searches found the items of that value alone
            assert_eq!(rest.refusal, None, "{text}");
            assert_eq!(rest.clauses, Query::parse_rest(read).clauses, "{text}");
            assert_eq!(graphql.clauses, Query::parse(read).clauses, "{text}");
        }
        for (text, read) in [
            (
                "created:>2012-01-01 -created:\">2012-01-01 ..2010-01-01\"",
                "-created:>2012-01-01",
            ),
            (
                "created:\">2012-01-01 ..2010-01-01\" -created:>2012-01-01",
                "-created:>2012-01-01",
            ),
            ("comments:\">=5 zzz\" -comments:>=5", "-comments:>=5"),
        ] {
            // When REST search parses a positive and a negated value with the same first word
            let q = Query::parse_rest(text);

            // Then the negated one drops the positive one, as live searches found the items
            // of the negated one alone
            assert_eq!(q.clauses, Query::parse_rest(read).clauses, "{text}");
        }
        for (text, refusal) in [
            ("comments:\">x 5\"", Refusal::NotNumeric("x")),
            ("comments:\">5x zzz\"", Refusal::NotNumeric("5x")),
            (
                "created:\">2010-01-01..2012 zzz\"",
                Refusal::NotDate("2010-01-01..2012"),
            ),
            ("created:\">zzz 2012-01-01\"", Refusal::NotDate("zzz")),
            ("comments:>", Refusal::NotNumeric(">")),
            ("comments:\"> \"", Refusal::NotNumeric(">")),
            ("created:<", Refusal::NotDate("<")),
            ("comments:>=", Refusal::NotNumeric("=")),
            ("comments:\"<=\t\"", Refusal::NotNumeric("=")),
            ("created:\"<= \"", Refusal::NotDate("=")),
            ("comments:\">5\" comments:>", Refusal::NotNumeric(">")),
        ] {
            // When REST search parses an operator whose first word is no count or date, or
            // an operator with no word after it, which GitHub reads as a value or as `>` or
            // `<` before `=`
            let q = Query::parse_rest(text);

            // Then the refusal names that word, as live searches named it
            assert_eq!(q.refusal, Some(refusal), "{text}");
        }
    }

    #[test]
    fn a_date_range_after_an_operator_is_no_date() {
        for (value, range, term) in [
            (
                ">2012..2011",
                Some("2012..2011"),
                word("created:>2012..2011", false),
            ),
            (
                "\"> 2012..2011\"",
                Some("2012..2011"),
                word("created:\"> 2012..2011", true),
            ),
            (
                "\"> 2011..2012\"",
                Some("2011..2012"),
                word("created:\"> 2011..2012", true),
            ),
            (
                ">2011-01-01..2012-01-01",
                None,
                word("created:>2011-01-01..2012-01-01", false),
            ),
            (
                "\"> 2012-01-01..2011-01-01\"",
                None,
                word("created:\"> 2012-01-01..2011-01-01", true),
            ),
        ] {
            // Given a created: value with an operator before a range
            let text = format!("created:{value}");

            // When it is read for REST and for GraphQL
            let (rest, graphql) = (Query::parse_rest(&text), Query::parse(&text));

            // Then REST refuses a range of years as no date and finds nothing for a range of
            // days, as live searches of jquery/jquery did, and GraphQL reads it as another
            // value that is no date, which it searches as the whole word, as a word that holds
            // a quote
            assert_eq!(rest.refusal, range.map(Refusal::NotDate), "{value}");
            if range.is_none() {
                assert_eq!(rest.groups, [Node::Any(Vec::new())], "{value}");
            }
            assert_eq!(
                graphql.clauses,
                Query::parse("created:>zzz").clauses,
                "{value}"
            );
            assert_eq!(graphql.terms, [term], "{value}");
        }
    }

    #[test]
    fn a_negated_count_range_with_the_text_but_not_the_sides_of_a_positive_one_drops_nothing() {
        for (positive, negated) in [
            ("comments:0...5", "-comments:\"0 .. .5\""),
            ("comments:\"0 .. .5\"", "-comments:0...5"),
        ] {
            // Given a positive and a negated range whose sides are `0.` and `5` or `0` and `.5`
            let text = format!("{positive} {negated}");

            // When REST search parses them together
            let q = Query::parse_rest(&text);

            // Then both apply, as live jquery/jquery searches found the 4157 of the first
            // range less the 619 of the second, and nothing in the other order
            let apart = [
                Query::parse_rest(positive).clauses,
                Query::parse_rest(negated).clauses,
            ]
            .concat();
            assert_eq!(q.clauses.len(), apart.len(), "{text}");
            assert!(apart.iter().all(|c| q.clauses.contains(c)), "{text}");
        }
    }

    #[test]
    fn a_count_range_is_the_first_word_pair_around_its_dots_as_live_github_reads_it() {
        use Refusal::{NotNumeric, Reversed};
        for (text, refusal) in [
            ("comments:\"5 ... 1\"", Reversed("5", "1")),
            ("comments:\"1 ....5\"", Reversed("1", ".5")),
            ("comments:\"5 ...\"", NotNumeric(".")),
            ("comments:\"1 .. . 5\"", NotNumeric(".")),
            ("comments:\"a b..5\"", NotNumeric("b")),
            ("comments:\"x y ..5\"", NotNumeric("y")),
            ("comments:\".. 5\"", NotNumeric(".. 5")),
            ("comments:\"1 2\"", NotNumeric("1 2")),
            ("comments:5..1 -comments:1..5", Reversed("5", "1")),
        ] {
            // When REST search parses a count with white space or text around its range
            let q = Query::parse_rest(text);

            // Then it gets the refusal that live searches of jquery/jquery gave
            assert_eq!(q.refusal, Some(refusal), "{text}");
        }
    }

    #[test]
    fn a_bad_count_names_the_value_that_live_github_names() {
        use Refusal::{NotNumeric, Reversed};
        for (text, refusal) in [
            ("comments:1..0", Reversed("1", "0")),
            ("comments:05..2", Reversed("05", "2")),
            ("reactions:3..-1", Reversed("3", "-1")),
            ("comments:2.5..1", Reversed("2.5", "1")),
            ("comments:0x10..1", Reversed("0x10", "1")),
            ("comments:0b10..1", Reversed("0b10", "1")),
            ("comments:0o20..1", Reversed("0o20", "1")),
            ("comments:0d10..9", Reversed("0d10", "9")),
            ("comments:09..8", Reversed("09", "8")),
            ("comments:010.5..9", Reversed("010.5", "9")),
            ("comments:0b10e1", NotNumeric("0b10e1")),
            ("comments:0b10.1", NotNumeric("0b10.1")),
            (
                "comments:10000000000000000000..1",
                Reversed("10000000000000000000", "1"),
            ),
            (
                "comments:-5..-10000000000000000000",
                Reversed("-5", "-10000000000000000000"),
            ),
            (
                "comments:9007199254740993..9007199254740992",
                Reversed("9007199254740993", "9007199254740992"),
            ),
            (
                "comments:0x20000000000001..9007199254740992.0",
                Reversed("0x20000000000001", "9007199254740992.0"),
            ),
            (
                "comments:-9007199254740992.0..-9007199254740993",
                Reversed("-9007199254740992.0", "-9007199254740993"),
            ),
            (
                "comments:100000000000000000000000000000000000000000..99999999999999999999999999999999999999999",
                Reversed(
                    "100000000000000000000000000000000000000000",
                    "99999999999999999999999999999999999999999",
                ),
            ),
            ("comments:>2..1", NotNumeric("2..1")),
            ("comments:>=1..x", NotNumeric("1..x")),
            ("interactions:2..x", NotNumeric("x")),
            ("comments:1.5..x", NotNumeric("x")),
            ("comments:1..0..3", NotNumeric("1..0")),
            ("comments:5..2..1", NotNumeric("5..2")),
            ("comments:1....2", NotNumeric("1..")),
            ("comments:x..1..2", NotNumeric("x..1")),
            ("comments:1..2..x", NotNumeric("1..2")),
            ("comments:..5", NotNumeric("..5")),
            ("comments:5..", NotNumeric("5..")),
            ("comments:1x", NotNumeric("1x")),
            ("comments:1.2.3", NotNumeric("1.2.3")),
            ("comments:1e", NotNumeric("1e")),
            ("comments:e1", NotNumeric("e1")),
            ("comments:-", NotNumeric("-")),
            ("comments:--1", NotNumeric("--1")),
            ("comments:NaN", NotNumeric("NaN")),
            ("comments:Infinity", NotNumeric("Infinity")),
            ("comments:inf", NotNumeric("inf")),
            ("comments:0x", NotNumeric("0x")),
            ("comments:1d", NotNumeric("1d")),
            ("comments:\" \"", NotNumeric("")),
            ("comments:\" abc \"", NotNumeric("abc")),
            ("comments:\"a ..5\"", NotNumeric("a")),
            ("comments:\" a..5\"", NotNumeric("a")),
            ("comments:\"5..1 \"", Reversed("5", "1")),
            ("comments:\"\u{a0}5\"", NotNumeric("\u{a0}5")),
            ("comments:\"\0abc\"", NotNumeric("abc")),
            ("comments:\">\x005\"", NotNumeric("\x005")),
            ("comments:\"1..\x005\"", NotNumeric("\x005")),
            ("comments:\"1\x00..5\"", NotNumeric("1\x00")),
            ("comments:\"1..\x00*\"", NotNumeric("\x00*")),
        ] {
            // When REST search parses a count that is out of order or no number
            let q = Query::parse_rest(text);

            // Then it gets the refusal that live searches gave
            assert_eq!(q.refusal, Some(refusal), "{text}");
        }
    }

    #[test]
    fn a_count_reads_as_a_ruby_number_as_github_validates_it() {
        for (value, valid) in [
            ("1.e5", true),
            ("+.5", true),
            ("-0x1", true),
            ("0x1.8p1", true),
            ("0x.", true),
            ("00.5", true),
            ("1e1_0", true),
            ("0x1_f", true),
            ("0X1F", true),
            ("0b10", true),
            ("0O20", true),
            ("0d10", true),
            ("0_10", true),
            ("08", true),
            ("0b_1", false),
            ("0b12", false),
            ("0o8", false),
            ("0d", false),
            ("0d1.5", false),
            (".", false),
            ("+", false),
            ("1_", false),
            ("_1", false),
            ("1__0", false),
            ("1._5", false),
            ("0x_1", false),
            ("0x-1", false),
            ("0xp1", false),
            ("0x1p", false),
            ("1e5.5", false),
            ("1e_1", false),
            ("1e-_5", false),
            ("1.5e", false),
        ] {
            // Given a count value that Ruby's Float() accepts or refuses
            let text = format!("comments:{value}");

            // When REST search parses it
            let q = Query::parse_rest(&text);

            // Then only a value that Float() refuses is no number
            assert_eq!(q.refusal.is_none(), valid, "{value}");
        }
    }

    #[test]
    fn a_count_that_the_search_index_cannot_read_finds_nothing_even_negated() {
        for text in [
            "comments:0x1",
            "comments:0x.",
            "comments:0b10",
            "comments:1_0",
            "comments:1.5_5",
            "comments:1e19",
            "comments:1e400",
            "comments:10000000000000000000",
            "comments:9223372036854775808",
            "comments:<10000000000000000000",
            "comments:0..10000000000000000000",
            "comments:-9223372036854775809..0",
            "-comments:>10000000000000000000",
            "-comments:0x1",
            "comments:0..2147483648",
            "comments:0..2147483647.5",
            "comments:-2147483648.5..5",
            "comments:-9223372036854775808.5..0",
            "reactions:0..2147483648",
            "interactions:0x1.8p1",
            "interactions:9223372036854775808",
            "interactions:-9223372036854775809..0",
            "interactions:1.0e-2147483647",
            "interactions:1e-2147483648",
            "interactions:0.0e-2147483647",
            "interactions:1.0e-2147483646",
            "interactions:1e-536870920",
            "interactions:>=1.0e-2147483647",
        ] {
            // When REST search parses a number that GitHub accepts but its search index cannot
            // read as a whole number
            let q = Query::parse_rest(text);

            // Then it finds nothing, as live searches gave
            assert_eq!(q.refusal, None, "{text}");
            assert_eq!(q.groups, [Node::Any(Vec::new())], "{text}");
        }
    }

    #[test]
    fn a_count_finds_the_whole_counts_inside_its_value_as_live_github_does() {
        for (value, found) in [
            ("1", vec![1]),
            ("1.0", vec![1]),
            ("1e0", vec![1]),
            ("1.", vec![1]),
            ("01", vec![1]),
            ("+5", vec![5]),
            ("\" 1\"", vec![1]),
            ("\"1 \"", vec![1]),
            ("1.0000000000000000001", vec![1]),
            ("1.5", vec![]),
            (".5", vec![]),
            ("1.5..3", vec![2, 3]),
            ("1..1.5", vec![1]),
            ("5e-1..2", vec![1, 2]),
            (">1.5", vec![2, 3, 4, 5]),
            (">=1.5", vec![2, 3, 4, 5]),
            (">0.5", vec![1, 2, 3, 4, 5]),
            ("<1.5", vec![0, 1]),
            ("<=1.5", vec![0, 1]),
            ("<-0.5", vec![]),
            ("-0.5..0.5", vec![0]),
            ("-2147483648..0", vec![0]),
            ("0..2147483647", vec![0, 1, 2, 3, 4, 5]),
            ("0x1.8p1", vec![3]),
            ("0x1P+1", vec![2]),
            ("0x1.0000000000000801p1", vec![]),
            ("0x1.00000000000008p1", vec![2]),
            ("0x1.00000000000018p1", vec![]),
            ("0x1.00000000000008000001p0..1", vec![]),
            ("0x1.000000000000081p-1100", vec![0]),
            ("5.99999999999999999", vec![]),
            ("010..9", vec![]),
            ("1...2", vec![1, 2]),
        ] {
            // Given a comments: value in a decimal form or with spaces in its quotes
            let text = format!("comments:{value}");

            // When REST search parses it
            let q = Query::parse_rest(&text);

            // Then it finds the comment counts from 0 to 5 that a live search found
            let [
                Clause {
                    negated: false,
                    any,
                },
            ] = q.clauses.as_slice()
            else {
                panic!("{value}: {:?}", q.clauses);
            };
            let [Filter::Count(Count::Comments, bounds)] = any.as_slice() else {
                panic!("{value}: {any:?}");
            };
            let admitted: Vec<i64> = (0..=5).filter(|&n| bounds.admits(n)).collect();
            assert_eq!(admitted, found, "{value}");
        }
    }

    #[test]
    fn a_long_count_reads_exactly_as_live_github_does() {
        let ten = BigUint::from(10_u8).pow(1500);
        let zeros = "0".repeat(300);
        let tiny = format!("0x1{}p-1500", "0".repeat(150));
        for (text, reversed) in [
            (format!("comments:{ten}..0x{:x}", &ten - 1_u8), true),
            (format!("comments:{ten}..0x{ten:x}"), false),
            (format!("comments:0x1.{zeros}p0..0"), true),
            (format!("comments:{tiny}..0"), true),
            (format!("comments:{}..1.5", "9".repeat(2000)), true),
            (format!("comments:{}", "9".repeat(1_000_000)), false),
        ] {
            // When REST search parses a count with a long end
            let q = Query::parse_rest(&text);

            // Then it refuses a range only when Ruby orders its ends the wrong way, as live
            // searches answered
            assert_eq!(
                matches!(q.refusal, Some(Refusal::Reversed(..))),
                reversed,
                "{}",
                &text[..40]
            );
        }

        for (value, found) in [
            (format!("0x1.{zeros}p1"), vec![2]),
            (format!("0x{}p-1199", "f".repeat(300)), vec![2]),
            (tiny, vec![]),
        ] {
            // Given a hex count whose mantissa or exponent is beyond a double
            let text = format!("comments:{value}");
            let q = Query::parse_rest(&text);

            // Then it finds the comment counts that a live search found
            let [Clause { any, .. }] = q.clauses.as_slice() else {
                panic!("{:?}", q.clauses);
            };
            let [Filter::Count(Count::Comments, bounds)] = any.as_slice() else {
                panic!("{any:?}");
            };
            let admitted: Vec<i64> = (0..=5).filter(|&n| bounds.admits(n)).collect();
            assert_eq!(admitted, found, "{}", &value[..12]);
        }
    }

    #[test]
    fn an_interactions_end_reads_as_a_64_bit_whole_number_as_live_github_does() {
        for (value, low, high) in [
            ("0..9223372036854775807", 0, i64::MAX),
            ("-9223372036854775808.5..0", i64::MIN, 0),
            ("5.99999999999999999..6", 5, 6),
            ("1e-1000", 0, 0),
            ("1e-1000000", 0, 0),
            ("0.0e-2147483646", 0, 0),
        ] {
            // Given an interactions: value at the edge of the 64-bit index field
            let text = format!("interactions:{value}");

            // When REST search parses it
            let q = Query::parse_rest(&text);

            // Then it keeps the ends that a live search kept
            let [Clause { any, .. }] = q.clauses.as_slice() else {
                panic!("{value}: {:?}", q.clauses);
            };
            let [Filter::Count(Count::Interactions, bounds)] = any.as_slice() else {
                panic!("{value}: {any:?}");
            };
            assert_eq!(
                (bounds.low, bounds.high),
                (Some(low), Some(high)),
                "{value}"
            );
        }
    }

    #[test]
    fn date_range_ends_swap_when_the_first_sorts_after_the_second_as_live_github_does() {
        let issue = Timestamp::parse("2011-05-09T19:10:00Z").ok();
        for (ends, found) in [
            ("T19:00..2011-05-09T19", false),
            ("T19..2011-05-09T19:00", false),
            ("T19..2011-05-09T19", true),
            ("T19:10:00Z..2011-05-09T19:10:00.9Z", false),
            ("T19:10:00.9Z..2011-05-09T19:10:00Z", false),
            ("T19:10:00..2011-05-09T19:10:00.9", true),
            ("T19:10:00.0Z..2011-05-09T19:10:00.9Z", true),
            ("T19:10:00.9Z..2011-05-09T19:10:01Z", false),
            ("T19:10:00.5..2011-05-09T19:09:59", true),
            ("T20:00:00+01:00..2011-05-09T19:30:00Z", false),
            ("T19:30:00Z..2011-05-09T20:00:00+01:00", false),
            ("T19..2011-05-09", true),
        ] {
            // Given a range of two times of 2011-05-09
            let value = format!("2011-05-09{ends}");

            // When it is read
            let Some(Bounds { low, high }) = date(&value) else {
                panic!("{value}");
            };

            // Then it covers issue 1 of octocat/Hello-World exactly when the live search found it
            assert_eq!(low <= issue && issue <= high, found, "{value}");
        }
        for (value, same) in [
            ("2011-05-10..*", ">=2011-05-10"),
            ("*..2011-05-10", "<=2011-05-10"),
        ] {
            // When an open end is a star
            // Then the ends keep their order
            assert_eq!(date(value), date(same), "{value}");
        }
    }

    #[test]
    fn quoted_values_lists_and_unknown_qualifiers() {
        // Given quoted label lists, a quoted phrase, a scope and an unknown qualifier
        let text = r#"label:"good first issue",bug label:Docs "Exact Phrase" in:title color:v1 sort:created-asc"#;

        // When it is parsed
        let q = Query::parse(text);

        // Then each label qualifier is one OR group, and the unknown qualifier is a term
        assert_eq!(
            q.clauses.iter().map(|c| c.any.clone()).collect::<Vec<_>>(),
            [
                vec![Filter::Label(vec!["good first issue", "bug"])],
                vec![Filter::Label(vec!["Docs"])]
            ]
        );
        assert_eq!(
            q.terms,
            [word("Exact Phrase", true), word("color:v1", false)]
        );
        assert!(q.scope.title && !q.scope.body);
        assert_eq!((q.sort, q.ascending), (SortKey::Created, true));
    }

    #[test]
    fn parentheses_group_only_outside_quotes_and_unbalanced_ends() {
        // Given a group of a word with balanced parentheses and a quoted label with some
        let q = Query::parse(r#"(f(x) OR label:"needs (triage)") AND plain"#);

        // Then both parts stay whole, AND is no word and makes the label before it required,
        // and f(x) beside OR only ranks, as live must OR readme AND created found the 31 of
        // readme created
        assert_eq!(q.terms, [word("plain", false)]);
        assert_eq!(q.optional, [word("f(x)", false)]);
        assert_eq!(
            q.filters(),
            [(false, &Filter::Label(vec!["needs (triage)"]))]
        );
        assert_eq!(q.groups, []);
    }

    #[test]
    fn deep_parentheses_and_long_not_chains_parse_without_deep_recursion() {
        // Given 100000 pairs of parentheses around a word and a label, and 100000 NOT words
        // before a word
        let parens = format!("{}x label:x{}", "(".repeat(100_000), ")".repeat(100_000));
        let nots = format!("{}x", "NOT ".repeat(100_000));

        // When each is parsed
        let grouped = Query::parse(&parens);
        let negated = Query::parse(&nots);

        // Then the parse ends with the word and the label filter, and NOT before NOT finds
        // nothing, as live NOT NOT readme did
        assert_eq!(grouped.terms, [word("x", false)]);
        assert_eq!(grouped.filters(), [(false, &Filter::Label(vec!["x"]))]);
        assert!(negated.finds_nothing());
    }

    #[test]
    fn not_before_a_qualifier_reads_as_a_dash() {
        for qualifier in [
            "is:open",
            "is:draft",
            "is:merged",
            "type:pr",
            "no:label",
            "label:bug",
            "comments:>1",
        ] {
            // Given a word and a qualifier that is an operand, after NOT and after a dash
            let (not, dash) = (format!("x NOT {qualifier}"), format!("x -{qualifier}"));

            // When each is parsed
            let (not, dash) = (Query::parse(&not), Query::parse(&dash));

            // Then both read the same, as GraphQL search reads NOT before a qualifier as a dash
            assert_eq!(not, dash, "{qualifier}");
        }
    }

    #[test]
    fn a_qualifier_without_an_operand_leaves_not_and_or_to_the_next_word() {
        for (text, same_as) in [
            ("parser NOT in:xyz proposal", "parser NOT proposal in:xyz"),
            (
                "parser NOT in:title proposal",
                "parser NOT proposal in:title",
            ),
            ("parser OR in:title proposal", "parser OR proposal in:title"),
            ("parser in:title OR proposal", "parser OR proposal in:title"),
            (
                "parser NOT sort:created-asc proposal",
                "parser NOT proposal sort:created-asc",
            ),
            ("parser OR -in:title proposal", "parser OR proposal"),
            ("parser NOT -is:open proposal", "parser NOT proposal"),
        ] {
            // Given a text where NOT or OR stands next to a qualifier that applies to the whole
            // search or is ignored
            // When it is parsed
            let (q, same) = (Query::parse(text), Query::parse(same_as));

            // Then NOT and OR join the words around the qualifier, as live octocat/Hello-World
            // searches found 905 items for both readme NOT in:xyz must and readme NOT must, and
            // 925 for both must OR in:xyz readme and must OR readme, and live jquery/jquery
            // issue searches gave the same 287 items in the same order for ajax NOT
            // sort:created-asc deferred and ajax NOT deferred sort:created-asc
            assert_eq!(q, same, "{text}");
        }

        // When NOT stands before in:title
        let q = Query::parse("parser NOT in:title proposal");

        // Then it leaves out proposal and the search reads only titles
        assert_eq!(q.terms, [word("parser", false)]);
        assert_eq!(q.excluded, [word("proposal", false)]);
        assert!(q.scope.title && !q.scope.body && !q.scope.comments);
    }

    #[test]
    fn rest_operators_need_a_word_on_each_side() {
        // Given the words that live REST searches of octocat/Hello-World left after qualifiers
        let cases: &[(&[&str], bool)] = &[
            (&["must", "OR", "world"], true),
            (&["NOT", "must"], true),
            (&["must", "(OR", "world)"], true),
            (&["must", "OR", "OR", "world"], false),
            (&["OR", "must"], false),
            (&["must", "OR"], false),
            (&["must", "NOT"], false),
            (&["must", "AND", "NOT", "readme"], true),
            (&["NOT", "NOT", "readme"], false),
            (&["readme", "NOT", "NOT", "created"], false),
        ];

        // Then only the searches that GitHub ran have their operators joined to words
        for (words, joined) in cases {
            assert_eq!(operators_join_words(words), *joined, "{words:?}");
        }
    }

    #[test]
    fn ranges_read_as_github_documents_them() {
        // Given the range forms of the search syntax docs
        let day = |d: &str| match moment(d) {
            Some(Moment::Span(low, _)) => Some(low),
            _ => None,
        };
        let cases = [
            (">10", Some(11), None),
            (">=10", Some(10), None),
            ("<10", None, Some(9)),
            ("<=10", None, Some(10)),
            ("10..50", Some(10), Some(50)),
            ("10..*", Some(10), None),
            ("*..10", None, Some(10)),
            ("7", Some(7), Some(7)),
            (">9223372036854775807", Some(i64::MAX), None),
            ("<-9223372036854775808", None, Some(i64::MIN)),
        ];

        // When each is read as a count
        // Then the bounds are inclusive
        for (text, low, high) in cases {
            assert_eq!(count(text, long_end), Some(Bounds { low, high }), "{text}");
        }
        assert_eq!(count("many", long_end), None);

        // When a date is read
        // Then a bare day covers the whole UTC day
        let d = date("2019-03-25").unwrap_or_else(|| panic!("a day"));
        assert_eq!(d.low, day("2019-03-25"));
        assert_eq!(d.high, day("2019-03-26").map(|t| t.plus_seconds(-1)));
        let after = date(">2019-03-25").unwrap_or_else(|| panic!("after a day"));
        assert_eq!(after.low, day("2019-03-26"));
        let before = date("<2019-03-25").unwrap_or_else(|| panic!("before a day"));
        assert_eq!(before.high, day("2019-03-25").map(|t| t.plus_seconds(-1)));
    }

    #[test]
    fn negation_sort_keys_and_not() {
        // Given negated qualifiers, a NOT term and a reaction sort key
        let q = Query::parse("-label:bug -author:app/robot -is:pr NOT spec sort:reactions--1-asc");

        // Then each negated qualifier is its own clause and -is:pr is dropped as GitHub drops it
        assert_eq!(
            q.clauses,
            [
                Clause {
                    negated: true,
                    any: vec![Filter::Label(vec!["bug"])]
                },
                Clause {
                    negated: true,
                    any: vec![Filter::Person(Person::Author, "app/robot")]
                },
            ]
        );
        assert_eq!(q.excluded, [word("spec", false)]);
        assert_eq!(q.terms, []);
        assert_eq!(
            (q.sort, q.ascending),
            (SortKey::Reactions(Some(ReactionContent::ThumbsDown)), true)
        );
        assert_eq!(
            sort_key("reactions-asc"),
            Some((SortKey::Reactions(None), true))
        );
    }
}
