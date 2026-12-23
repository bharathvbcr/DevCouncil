//! The ledger's stored reason text and its expansion are exact inverses.
//!
//! The store keeps `write_ledger_reason_text` output and every reader sees
//! `expand_ledger_reason_text` of it (the `generation_unresolved` view does the
//! same expansion in SQL). If the pair ever stops round-tripping, a reader is
//! handed a reason the resolver never wrote, and nothing else would notice.

use devmap_resolve::model::{LangFamily, Resolution};
use devmap_resolve::{
    expand_ledger_reason_text, write_ledger_reason_text, LEDGER_REASON_PATH_SLOT,
    LEDGER_REASON_TEMPLATE_MARK,
};

fn unresolved(reason: &str) -> Resolution {
    Resolution::Unresolved {
        reason: reason.to_string(),
    }
}

fn stored(resolution: &Resolution, callee: &str, file: &str) -> String {
    let mut out = String::from("left over from the previous row");
    write_ledger_reason_text(&mut out, resolution, callee, file);
    out
}

fn assert_round_trips(resolution: &Resolution, callee: &str, file: &str) -> String {
    let text = stored(resolution, callee, file);
    assert_eq!(
        expand_ledger_reason_text(&text, callee, file),
        format!("{resolution:?}"),
        "stored {text:?} for callee {callee:?} in {file:?}"
    );
    text
}

#[test]
fn a_reason_naming_its_callee_and_file_becomes_one_template() {
    let first = assert_round_trips(
        &unresolved("no resolution ladder rung matched \"unwrap\" in src/a.rs family Rust"),
        "unwrap",
        "src/a.rs",
    );
    let second = assert_round_trips(
        &unresolved("no resolution ladder rung matched \"expect\" in src/deep/b.rs family Rust"),
        "expect",
        "src/deep/b.rs",
    );
    assert_eq!(
        first, second,
        "two sites of one shape share one stored text"
    );
    assert!(first.starts_with(LEDGER_REASON_TEMPLATE_MARK));
    assert!(first.contains(LEDGER_REASON_PATH_SLOT));
    assert!(!first.contains("unwrap") && !first.contains("src/a.rs"));
}

#[test]
fn a_reason_naming_neither_is_stored_as_it_is_formatted() {
    let resolution = unresolved("the callee is a local binding whose value is not known");
    let text = assert_round_trips(&resolution, "f", "src/a.rs");
    assert_eq!(text, format!("{resolution:?}"));
}

#[test]
fn every_variant_round_trips_not_only_unresolved() {
    let ambiguous = Resolution::AmbiguousGlobal {
        candidates: vec![
            ("src/a.rs".to_string(), "src/a.rs::helper".to_string()),
            ("src/b.rs".to_string(), "src/b.rs::helper".to_string()),
        ]
        .into(),
        family: LangFamily::Rust,
    };
    let text = assert_round_trips(&ambiguous, "helper", "src/a.rs");
    assert!(
        text.starts_with(LEDGER_REASON_TEMPLATE_MARK),
        "the candidate list names the source file, so it is a template: {text:?}"
    );
    assert_round_trips(&ambiguous, "helper", "src/unrelated.rs");
}

#[test]
fn names_that_overlap_the_sentence_or_each_other_still_round_trip() {
    let cases: &[(&str, &str, &str)] = &[
        // The callee is a word of the sentence, and a substring of the path.
        ("no rung matched \"in\" in in family in", "in", "in"),
        ("no rung matched \"a\" in a/a.rs family Rust", "a", "a/a.rs"),
        // The path is a substring of the quoted callee and the other way round.
        ("matched \"src/a.rs\" in src/a.rs", "src/a.rs", "src/a.rs"),
        ("matched \"x\" in \"x\"", "x", "\"x\""),
        // The callee appears unquoted only: nothing to lift for it.
        ("callee foo is unknown in lib/foo.py", "foo", "lib/foo.py"),
        // Repeated and adjacent occurrences.
        ("\"f\"\"f\" a.py a.pya.py \"f\"", "f", "a.py"),
        // Empty names must not turn into a replace-everywhere.
        ("no rung matched \"\" in  family", "", ""),
        ("no rung matched \"\" in a.py", "", "a.py"),
        // Characters `Debug` escapes, in every position.
        (
            "matched \"q\\\"uote\" in dir\\file.rs",
            "q\"uote",
            "dir\\file.rs",
        ),
        ("tab\there \u{e9}\u{4e2d}\u{1f600} \"n\"", "n", "\u{e9}.py"),
        ("line\nbreak \"n\" in a.rs", "n", "a.rs"),
    ];
    for (reason, callee, file) in cases {
        assert_round_trips(&unresolved(reason), callee, file);
    }
}

#[test]
fn a_name_carrying_a_slot_character_is_never_templated() {
    // `Debug` escapes control characters in the sentence itself, so the only
    // way a raw slot character reaches the text is through the names the
    // expansion would splice back in. Those rows are stored verbatim.
    for (callee, file) in [
        ("has\u{1}mark", "a.rs"),
        ("has\u{2}slot", "a.rs"),
        ("f", "dir\u{1}/a.rs"),
        ("f", "dir\u{2}/a.rs"),
    ] {
        let resolution = unresolved(&format!("no rung matched \"{callee}\" in {file}"));
        let text = assert_round_trips(&resolution, callee, file);
        assert_eq!(text, format!("{resolution:?}"));
    }
    // And a sentence that mentions the escaped form of one is still exact.
    assert_round_trips(&unresolved("raw \u{1} and \u{2} in a.rs"), "f", "a.rs");
}

#[test]
fn a_verbatim_text_is_never_mistaken_for_a_template() {
    // Every formatted `Resolution` starts with its variant name.
    for reason in ["", "\u{1}", "\u{1}\u{2}", "x"] {
        let text = stored(&unresolved(reason), "f", "a.rs");
        assert!(
            !text.starts_with(LEDGER_REASON_TEMPLATE_MARK)
                || expand_ledger_reason_text(&text, "f", "a.rs")
                    == format!("{:?}", unresolved(reason))
        );
        assert_round_trips(&unresolved(reason), "f", "a.rs");
    }
}
