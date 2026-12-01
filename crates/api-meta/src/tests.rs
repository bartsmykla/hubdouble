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
fn the_saying_follows_the_clock_and_two_live_sayings_are_among_them() {
    // Given fourteen seconds in a row, before and after the epoch
    let seconds = -14..14;

    // When each second picks its saying
    let said: Vec<&str> = seconds.map(|s| saying(Timestamp(s))).collect();

    // Then every second has one, a second always has the same one, and GitHub's own are there
    assert_eq!(said[..14], said[14..]);
    assert!(said.contains(&"Design for failure."));
    assert!(said.contains(&"Keep it logically awesome."));
    assert_eq!(saying(Timestamp(5)), saying(Timestamp(5)));
}
