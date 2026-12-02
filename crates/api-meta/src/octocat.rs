use hubdouble_model::{ApiError, Timestamp};
use hubdouble_rest::{Ctx, Reply};

const ZEN: [&str; 15] = [
    "Accessible for all.",
    "Responsive is better than fast.",
    "It's not fully shipped until it's fast.",
    "Anything added dilutes everything else.",
    "Practicality beats purity.",
    "Approachable is better than simple.",
    "Mind your words, they are important.",
    "Speak like a human.",
    "Half measures are as bad as nothing at all.",
    "Encourage flow.",
    "Non-blocking is better than blocking.",
    "Favor focus over features.",
    "Avoid administrative distraction.",
    "Design for failure.",
    "Keep it logically awesome.",
];
const TEXT: &str = "text/plain;charset=utf-8";
const OCTOCAT: &str = "application/octocat-stream";
const FRAME: usize = 2;
const TAIL: usize = 4;
const BELOW: &str = "            MMMM::- -:::::::- -::MMMM    |/
             MM~:~ 00~:::::~ 00~:~MM
        .. MMMMM::.00:::+:::.00::MMMMM ..
              .MM::::: ._. :::::MM.
                 MMMM;:::::;MMMM
          -MM        MMMMMMM
          ^  M+     MMMMMMMMM
              MMMMMMM MM MM MM
                   MM MM MM MM
                   MM MM MM MM
                .~~MM~MM~MM~MM~~.
             ~~~~MM:~MM~~~MM~:MM~~~~
            ~~~~~~==~==~~~==~==~~~~~~
             ~~~~~~==~==~==~==~~~~~~
                 :~==~==~==~==~~
";

pub(crate) fn saying(now: Timestamp) -> &'static str {
    let at = usize::try_from(now.unix().rem_euclid(15)).unwrap_or(0);
    ZEN[at]
}

#[expect(clippy::unnecessary_wraps, reason = "a handler returns a Result")]
pub(crate) fn zen(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    Ok(Reply::raw(TEXT, saying(ctx.now())))
}

#[expect(clippy::unnecessary_wraps, reason = "a handler returns a Result")]
pub(crate) fn octocat(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let words = ctx
        .query()
        .get("s")
        .filter(|s| speakable(s))
        .unwrap_or_else(|| saying(ctx.now()));
    Ok(Reply::raw(OCTOCAT, draw(words)))
}

pub(crate) fn speakable(words: &str) -> bool {
    words
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_' | b',' | b'/'))
        && words.bytes().any(|b| b != b' ')
}

pub(crate) fn draw(words: &str) -> String {
    let inner = words.chars().count() + FRAME;
    let mut out = String::with_capacity(BELOW.len() + 4 * (inner + 48));
    out.push_str("\n               MMM.           .MMM\n");
    out.push_str("               MMMMMMMMMMMMMMMMMMM\n");
    out.push_str("               MMMMMMMMMMMMMMMMMMM      ");
    out.extend(std::iter::repeat_n('_', inner));
    out.push_str("\n              MMMMMMMMMMMMMMMMMMMMM    |");
    out.extend(std::iter::repeat_n(' ', inner));
    out.push_str("|\n             MMMMMMMMMMMMMMMMMMMMMMM   | ");
    out.push_str(words);
    out.push_str(" |\n            MMMMMMMMMMMMMMMMMMMMMMMM   |_   ");
    out.extend(std::iter::repeat_n('_', inner.saturating_sub(TAIL)));
    out.push_str("|\n");
    out.push_str(BELOW);
    out
}
