//! A bare call whose declaration the parse lost is `unresolved`, not
//! `no_namesake`.
//!
//! `no_namesake` is an *explained* class: it says no symbol anywhere carries
//! the name, so there is nothing the call could have bound. That is evidence
//! only where every declaration in scope was read. On scholarlm at 155f2e82 a
//! Go 1.26 `new(expr)` put `readHybridSearchRequestBody`'s declaration inside
//! an ERROR region, and all five calls to it were filed `no_namesake` —
//! silent misses the honest-miss gate could not see. The `new(expr)` repair
//! removed that instance; this is the class: a region that could hold the
//! declaration, in the caller's file or (for Go) its package, makes the miss
//! unexplained.

use devmap_extract::extract_file;
use devmap_extract::model::{Extraction, ParseOutcome, SymbolKind};
use devmap_resolve::Resolver;

/// An unterminated composite literal in `broken`: tree-sitter-go 0.23 runs
/// the ERROR region on into the next declaration, so `helperLost` is not
/// extracted at all, and no parse repair covers it. (A malformed parameter
/// list, or most broken statements, leave the declaration standing; the
/// tests check the premise rather than assume it.)
const LOST: &str = "func broken() int {\n\tvar x = [\n\treturn 0\n}\n\nfunc helperLost(a, b int) int { return a }\n";

fn class_of(files: &[(&str, &str)], caller: &str, name: &str) -> (Vec<Extraction>, String) {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).unwrap();
    let classes: Vec<&str> = result
        .unresolved
        .iter()
        .filter(|u| u.source_symbol == caller && u.callee_name == name)
        .map(|u| u.class.label())
        .collect();
    assert_eq!(
        classes.len(),
        1,
        "one ledger row for {name} from {caller}: {classes:?}"
    );
    (extractions, classes[0].to_string())
}

/// The test's premise, checked rather than assumed: the declaration really is
/// missing from every symbol list, and the file says its parse may have lost
/// one.
fn assert_lost(extractions: &[Extraction], path: &str) {
    for x in extractions {
        assert!(
            !x.symbols.iter().any(|s| s.name == "helperLost"),
            "{}: the premise is a lost declaration, but helperLost was extracted",
            x.file_path
        );
    }
    let broken = extractions.iter().find(|x| x.file_path == path).unwrap();
    assert!(
        broken.parse_outcome.may_have_lost_declarations(),
        "{path}: {:?}",
        broken.parse_outcome
    );
}

#[test]
fn a_call_in_the_file_that_lost_the_declaration_is_unresolved() {
    let src =
        format!("package api\n\nfunc caller() int {{\n\treturn helperLost(1, 2)\n}}\n\n{LOST}");
    let (extractions, class) = class_of(&[("api/a.go", &src)], "api/a.go::caller", "helperLost");
    assert_lost(&extractions, "api/a.go");
    assert_eq!(class, "unresolved");
}

#[test]
fn a_call_in_another_file_of_the_go_package_is_unresolved() {
    let caller = "package api\n\nfunc caller() int {\n\treturn helperLost(1, 2)\n}\n";
    let broken = format!("package api\n\n{LOST}");
    let (extractions, class) = class_of(
        &[("api/a.go", caller), ("api/b.go", &broken)],
        "api/a.go::caller",
        "helperLost",
    );
    assert_lost(&extractions, "api/b.go");
    assert!(matches!(extractions[0].parse_outcome, ParseOutcome::Clean));
    assert_eq!(class, "unresolved");
}

#[test]
fn a_loss_in_another_package_explains_nothing_here() {
    let caller = "package api\n\nfunc caller() int {\n\treturn helperLost(1, 2)\n}\n";
    let broken = format!("package other\n\n{LOST}");
    let (extractions, class) = class_of(
        &[("api/a.go", caller), ("other/b.go", &broken)],
        "api/a.go::caller",
        "helperLost",
    );
    assert_lost(&extractions, "other/b.go");
    assert_eq!(
        class, "no_namesake",
        "a bare Go call reaches only its own package's declarations"
    );
}

#[test]
fn a_clean_corpus_with_no_namesake_stays_no_namesake() {
    let caller = "package api\n\nfunc caller() int {\n\treturn helperGone(1, 2)\n}\n";
    let (_, class) = class_of(&[("api/a.go", caller)], "api/a.go::caller", "helperGone");
    assert_eq!(class, "no_namesake");
}

#[test]
fn a_region_that_holds_no_name_cannot_hide_a_declaration() {
    let src = "package api\n\nfunc caller() int {\n\treturn helperGone(1, 2)\n}\n\n)\n";
    let (extractions, class) = class_of(&[("api/a.go", src)], "api/a.go::caller", "helperGone");
    let ParseOutcome::Partial {
        error_ranges,
        nameless_ranges,
    } = &extractions[0].parse_outcome
    else {
        panic!(
            "premise: a partial parse, got {:?}",
            extractions[0].parse_outcome
        );
    };
    assert!(
        !error_ranges.is_empty()
            && error_ranges
                .iter()
                .all(|r| r.end_byte <= r.start_byte || nameless_ranges.contains(r)),
        "premise: only nameless or zero-width regions: {error_ranges:?} / {nameless_ranges:?}"
    );
    assert!(extractions[0]
        .symbols
        .iter()
        .any(|s| s.kind == SymbolKind::Function && s.name == "caller"));
    assert_eq!(class, "no_namesake");
}
