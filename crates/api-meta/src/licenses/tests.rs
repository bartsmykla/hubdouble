use super::LICENSES;
use super::detect::{file_score, license_of};

fn body(key: &str) -> &'static str {
    LICENSES.iter().find(|l| l.key == key).unwrap().body
}

fn detected(text: &str) -> Option<&'static str> {
    license_of(text).map(|license| license.key.as_str())
}

#[test]
fn every_license_of_the_live_api_has_its_text() {
    // Given the 47 licenses that `GET /licenses/{key}` served on 2026-12-01

    // When the table is read
    let known = &*LICENSES;

    // Then each has a text, 13 are in the list and 3 of those are featured, as on GitHub
    assert_eq!(known.len(), 47);
    assert!(known.iter().all(|license| !license.body.is_empty()));
    assert_eq!(known.iter().filter(|l| l.listed).count(), 13);
    let featured: Vec<&str> = known
        .iter()
        .filter(|l| l.featured)
        .map(|l| l.key.as_str())
        .collect();
    assert_eq!(featured, ["apache-2.0", "gpl-3.0", "mit"]);
}

#[test]
fn every_known_text_is_its_own_license() {
    // Given the text of each known license as GitHub serves it

    // When each is detected
    let wrong: Vec<&str> = LICENSES
        .iter()
        .filter(|license| detected(license.body) != Some(license.key.as_str()))
        .map(|license| license.key.as_str())
        .collect();

    // Then each is found as itself
    assert_eq!(wrong, Vec::<&str>::new());
}

#[test]
fn a_filled_in_copyright_line_and_a_missing_title_keep_the_license() {
    // Given an MIT text with its year and holder filled in, as the LICENSE of cli/cli, and one
    // with no title and a holder without a year, as the MIT-LICENSE of rails/rails
    let filled = body("mit").replace("[year] [fullname]", "2019 GitHub Inc.");
    let untitled = body("mit").replace("MIT License\n\n", "").replace(
        "Copyright (c) [year] [fullname]",
        "Copyright (c) David Hansson",
    );

    // When each is detected
    let found = [detected(&filled), detected(&untitled)];

    // Then both are MIT, as GitHub names them
    assert_eq!(found, [Some("mit"), Some("mit")]);
}

#[test]
fn the_text_after_the_end_of_the_terms_does_not_count() {
    // Given the Apache text without its appendix, as the LICENSE-APACHE of rust-lang/rust
    let text = body("apache-2.0");
    let end = text.find("END OF TERMS AND CONDITIONS").unwrap();
    let terms = &text[..end + "END OF TERMS AND CONDITIONS".len()];

    // When it is detected
    let found = detected(terms);

    // Then it is Apache 2.0, as GitHub names it
    assert_eq!(found, Some("apache-2.0"));
}

#[test]
fn a_named_holder_and_other_list_markers_keep_the_license() {
    // Given the BSD 3-Clause text with the holder's name in its third clause, starred clauses
    // and a line that reserves all rights, as the LICENSE of golang/go and of django/django
    let text = body("bsd-3-clause")
        .replace(
            "Copyright (c) [year], [fullname]",
            "Copyright 2009 The Go Authors.\nAll rights reserved.",
        )
        .replace("the copyright holder nor", "Google LLC nor")
        .replace("1. ", "   * ")
        .replace("2. ", "   * ")
        .replace("3. ", "   * ");

    // When it is detected
    let found = detected(&text);

    // Then it is BSD 3-Clause, as GitHub names it
    assert_eq!(found, Some("bsd-3-clause"));
}

#[test]
fn a_license_under_a_long_note_is_no_known_license() {
    // Given the GPL 2.0 text under a note of a dozen lines, as the COPYING of git/git, which
    // GitHub names `other`
    let note = "Note that the only valid version of the GPL as far as this project is \
                concerned is this particular version of the license, unless explicitly \
                otherwise stated.\n"
        .repeat(4);
    let text = format!("{note}\n{}", body("gpl-2.0"));

    // When it is detected
    let found = detected(&text);

    // Then no known license is found
    assert_eq!(found, None);
}

#[test]
fn a_text_that_is_no_license_is_no_known_license() {
    // Given a short pointer to other files, as the COPYING of torvalds/linux
    let text = "The Linux Kernel is provided under:\n\n\tSPDX-License-Identifier: GPL-2.0\n";

    // When it and an empty file are detected
    let found = [detected(text), detected("")];

    // Then neither is a known license
    assert_eq!(found, [None, None]);
}

#[test]
fn license_file_names_score_as_licensee_scores_them() {
    // Given the example name of each pattern of licensee's `FILENAME_REGEXES`, with its score
    let expected = [
        ("LICENSE", 100),
        ("LICENCE.md", 95),
        ("LICENSE.TXT", 80),
        ("COPYING.TXT", 75),
        ("OFL.MD", 45),
        ("COPYRIGHT.TXT", 25),
        ("UNLICENSE", 100),
        ("COPYING", 90),
        ("copying.txt", 85),
        ("LICENSE.textile", 80),
        ("COPYING.textile", 75),
        ("LICENSE-MIT", 70),
        ("LICENSE_1_0.txt", 70),
        ("COPYING-MIT", 65),
        ("MIT-LICENSE", 60),
        ("my_project_license", 60),
        ("MIT-COPYING", 55),
        ("OFL.md", 50),
        ("OFL.textile", 45),
        ("OFL", 40),
        ("COPYRIGHT", 35),
        ("COPYRIGHT.txt", 30),
        ("COPYRIGHT.textile", 25),
        ("COPYRIGHT-MIT", 20),
        ("PATENTS", 15),
        ("PATENTS.txt", 10),
        ("README.md", 0),
        ("LICENSES", 0),
        ("LICENSE.spdx", 0),
        ("license.header", 0),
        (".license", 0),
        ("my.LICENSE.md", 0),
        ("relicense", 0),
        ("ÄBC-LICENSE", 0),
        ("LICENSE.v.٣", 0),
        ("LICENSE.v.3", 80),
    ];

    // When each is scored
    let scores: Vec<(&str, u32)> = expected
        .iter()
        .map(|(name, _)| (*name, file_score(name)))
        .collect();

    // Then each has licensee's score, where a preferred extension counts only in lower case,
    // so that `COPYRIGHT` ranks below `LICENSE-APACHE`, the file that live GitHub serves for
    // rust-lang/rust, which has both
    assert_eq!(scores, expected);
}
