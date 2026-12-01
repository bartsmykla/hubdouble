use hubdouble_model::Timestamp;

use crate::octocat::{draw, saying};

const LIVE_HELLO_THERE: &str = "
               MMM.           .MMM
               MMMMMMMMMMMMMMMMMMM
               MMMMMMMMMMMMMMMMMMM      _____________
              MMMMMMMMMMMMMMMMMMMMM    |             |
             MMMMMMMMMMMMMMMMMMMMMMM   | Hello there |
            MMMMMMMMMMMMMMMMMMMMMMMM   |_   _________|
            MMMM::- -:::::::- -::MMMM    |/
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

const LIVE_ONE_LETTER_BUBBLE: &str = "
               MMM.           .MMM
               MMMMMMMMMMMMMMMMMMM
               MMMMMMMMMMMMMMMMMMM      ___
              MMMMMMMMMMMMMMMMMMMMM    |   |
             MMMMMMMMMMMMMMMMMMMMMMM   | a |
            MMMMMMMMMMMMMMMMMMMMMMMM   |_   |
";

#[test]
fn the_octocat_says_the_words_in_a_bubble_of_their_width() {
    // Given the words of a live `GET /octocat?s=Hello%20there`

    // When the octocat is drawn with them
    let drawn = draw("Hello there");

    // Then it is the live answer, byte for byte
    assert_eq!(drawn, LIVE_HELLO_THERE);
}

#[test]
fn a_bubble_narrower_than_its_tail_has_no_bottom_line() {
    // Given the one letter of a live `GET /octocat?s=a`

    // When the octocat is drawn with it
    let drawn = draw("a");

    // Then the bubble is the live one, whose bottom has only the tail
    assert!(drawn.starts_with(LIVE_ONE_LETTER_BUBBLE));
}

#[test]
fn the_sayings_that_the_clock_picks_are_the_fifteen_of_live_github() {
    // Given fifteen seconds in a row, before and after the epoch
    let seconds = -15..15;

    // When each second picks its saying
    let said: Vec<&str> = seconds.map(|s| saying(Timestamp(s))).collect();

    // Then both rounds give the sayings that 75 live reads of `GET /zen` gave, each once
    assert_eq!(said[..15], said[15..]);
    let mut round = said[..15].to_vec();
    round.sort_unstable();
    assert_eq!(
        round,
        [
            "Accessible for all.",
            "Anything added dilutes everything else.",
            "Approachable is better than simple.",
            "Avoid administrative distraction.",
            "Design for failure.",
            "Encourage flow.",
            "Favor focus over features.",
            "Half measures are as bad as nothing at all.",
            "It's not fully shipped until it's fast.",
            "Keep it logically awesome.",
            "Mind your words, they are important.",
            "Non-blocking is better than blocking.",
            "Practicality beats purity.",
            "Responsive is better than fast.",
            "Speak like a human.",
        ]
    );
}
