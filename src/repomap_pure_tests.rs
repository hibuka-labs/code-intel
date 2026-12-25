//! Unit tests for the pure formatting helpers of the repo map (kept next to
//! the module so private fns stay testable; the behavioral suite lives in
//! `tests/repomap_map.rs`).

use super::*;

#[test]
fn skip_note_is_silent_when_nothing_was_skipped() {
    assert_eq!(skip_note(&std::collections::BTreeMap::new(), 0), None);
}

#[test]
fn skip_note_names_extensions_and_oversize_files() {
    let mut skipped = std::collections::BTreeMap::new();
    skipped.insert(".rb".to_string(), 3usize);
    skipped.insert(".go".to_string(), 1usize);
    let note = skip_note(&skipped, 2).unwrap();
    assert!(
        note.contains("no symbol grammar for .go (1), .rb (3)"),
        "{note}"
    );
    assert!(note.contains("2 file(s) over the size cap"), "{note}");
}

#[test]
fn skip_note_reports_only_oversize_when_the_grammar_set_is_complete() {
    let note = skip_note(&std::collections::BTreeMap::new(), 1).unwrap();
    assert_eq!(note, "skipped: 1 file(s) over the size cap");
}

#[test]
fn fold_ws_squishes_a_multiline_signature_to_one_line() {
    assert_eq!(
        fold_ws("fn launch_with(\n    platform: Platform,\n) LaunchOutcome"),
        "fn launch_with( platform: Platform, ) LaunchOutcome"
    );
    assert_eq!(fold_ws("fn tick()"), "fn tick()");
}
