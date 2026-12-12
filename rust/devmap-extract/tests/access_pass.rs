use devmap_extract::model::{AccessMode, ExtractedReference, Extraction, ReferenceKind};
use devmap_extract::treesitter::extract_treesitter;
use std::collections::HashSet;

fn name_refs<'a>(ext: &'a Extraction, name: &str) -> Vec<&'a ExtractedReference> {
    ext.references
        .iter()
        .filter(|r| r.kind == ReferenceKind::Name && r.name == name)
        .collect()
}

fn assert_no_duplicate_name_spans(ext: &Extraction) {
    let mut seen = HashSet::new();
    for r in ext
        .references
        .iter()
        .filter(|r| r.kind == ReferenceKind::Name)
    {
        let key = (r.span.start_byte, r.span.end_byte, r.name.as_str());
        assert!(
            seen.insert(key),
            "duplicate Name reference span detected for {} at {:?}",
            r.name,
            r.span
        );
    }
}

#[test]
fn rust_field_compound_mut_borrow_destructuring_and_static_access_modes() {
    let src = r#"
static mut GLOBAL_COUNTER: usize = 0;

struct State {
    count: usize,
    other: usize,
    readonly: usize,
    a: usize,
    b: usize,
}

fn take_mut(_v: &mut usize) {}
fn take_ref(_v: &usize) {}

fn mutate(s: &mut State, pair: (usize, usize)) -> usize {
    s.count = 1;
    s.count += 2;
    take_mut(&mut s.other);
    take_ref(&s.readonly);
    (s.a, s.b) = pair;
    unsafe {
        GLOBAL_COUNTER = 10;
        GLOBAL_COUNTER += 1;
        GLOBAL_COUNTER
    }
}
"#;
    let ext = extract_treesitter("src/lib.rs", "rust", src);
    assert_eq!(ext.unrecorded_access_sites, Some(0));
    assert_no_duplicate_name_spans(&ext);

    let count_modes: Vec<Option<AccessMode>> = name_refs(&ext, "count")
        .iter()
        .map(|r| r.access_mode)
        .collect();
    assert!(
        count_modes.contains(&Some(AccessMode::Write)),
        "expected Write for s.count = 1, got {count_modes:?}"
    );
    assert!(
        count_modes.contains(&Some(AccessMode::ReadWrite)),
        "expected ReadWrite for s.count += 2, got {count_modes:?}"
    );

    let other_modes: Vec<Option<AccessMode>> = name_refs(&ext, "other")
        .iter()
        .map(|r| r.access_mode)
        .collect();
    assert_eq!(
        other_modes,
        vec![Some(AccessMode::ReadWrite)],
        "&mut s.other must be ReadWrite"
    );

    let readonly_modes: Vec<Option<AccessMode>> = name_refs(&ext, "readonly")
        .iter()
        .map(|r| r.access_mode)
        .collect();
    assert_eq!(
        readonly_modes,
        vec![Some(AccessMode::Read)],
        "&s.readonly must be Read"
    );

    assert!(
        name_refs(&ext, "a")
            .iter()
            .any(|r| r.access_mode == Some(AccessMode::Write)),
        "tuple destructuring target s.a must be Write"
    );
    assert!(
        name_refs(&ext, "b")
            .iter()
            .any(|r| r.access_mode == Some(AccessMode::Write)),
        "tuple destructuring target s.b must be Write"
    );

    let global_modes: Vec<Option<AccessMode>> = name_refs(&ext, "GLOBAL_COUNTER")
        .iter()
        .map(|r| r.access_mode)
        .collect();
    assert!(
        global_modes.contains(&Some(AccessMode::Write)),
        "expected Write for GLOBAL_COUNTER = 10, got {global_modes:?}"
    );
    assert!(
        global_modes.contains(&Some(AccessMode::ReadWrite)),
        "expected ReadWrite for GLOBAL_COUNTER += 1, got {global_modes:?}"
    );
    assert!(
        global_modes.contains(&Some(AccessMode::Read)),
        "expected Read for GLOBAL_COUNTER return, got {global_modes:?}"
    );
}

#[test]
fn go_selector_compound_inc_dec_destructuring_and_global_recovery() {
    let src = r#"package main

var globalCount = 0

type State struct {
    count int
    a int
    b int
}

func pair() (int, int) { return 1, 2 }

func update(s *State) int {
    s.count = 1
    s.count += 2
    s.count++
    s.count--
    s.a, s.b = pair()
    globalCount = globalCount + 1
    globalCount++
    return globalCount + s.count
}
"#;
    let ext = extract_treesitter("main.go", "go", src);
    assert_eq!(ext.unrecorded_access_sites, Some(0));
    assert_no_duplicate_name_spans(&ext);

    let count_modes: Vec<Option<AccessMode>> = name_refs(&ext, "count")
        .iter()
        .map(|r| r.access_mode)
        .collect();
    assert!(
        count_modes.contains(&Some(AccessMode::Write)),
        "s.count = 1 must be Write, got {count_modes:?}"
    );
    assert_eq!(
        count_modes
            .iter()
            .filter(|m| **m == Some(AccessMode::ReadWrite))
            .count(),
        3,
        "s.count += 2, s.count++, s.count-- must produce 3 ReadWrite entries, got {count_modes:?}"
    );
    assert!(
        count_modes.contains(&Some(AccessMode::Read)),
        "return ... + s.count must be Read, got {count_modes:?}"
    );

    assert!(name_refs(&ext, "a")
        .iter()
        .any(|r| r.access_mode == Some(AccessMode::Write)));
    assert!(name_refs(&ext, "b")
        .iter()
        .any(|r| r.access_mode == Some(AccessMode::Write)));

    let global_modes: Vec<Option<AccessMode>> = name_refs(&ext, "globalCount")
        .iter()
        .map(|r| r.access_mode)
        .collect();
    assert!(
        global_modes.contains(&Some(AccessMode::Write)),
        "globalCount = ... must recover Write, got {global_modes:?}"
    );
    assert!(
        global_modes.contains(&Some(AccessMode::ReadWrite)),
        "globalCount++ must recover ReadWrite, got {global_modes:?}"
    );
    assert!(
        global_modes
            .iter()
            .filter(|m| **m == Some(AccessMode::Read))
            .count()
            >= 2,
        "both globalCount reads (RHS and return) must be recovered, got {global_modes:?}"
    );
}

#[test]
fn typescript_and_tsx_member_update_destructuring_and_global_recovery() {
    let ts_src = r#"
let sharedState = 0;
let leftVal = 0;
let rightVal = 0;

interface Box {
    count: number;
    label: string;
}

export function mutate(box: Box, src: { x: number; y: number }): number {
    box.count = 1;
    box.count += 2;
    box.count++;
    --box.count;
    [leftVal, rightVal] = [1, 2];
    ({ x: leftVal, y: rightVal } = src);
    sharedState = sharedState + 1;
    sharedState++;
    return sharedState + box.count;
}
"#;
    for (path, lang) in [("src/app.ts", "typescript"), ("src/App.tsx", "tsx")] {
        let ext = extract_treesitter(path, lang, ts_src);
        assert_eq!(
            ext.unrecorded_access_sites,
            Some(0),
            "unexpected unrecorded sites for {lang}: {:?}",
            ext.diagnostics
        );
        assert_no_duplicate_name_spans(&ext);

        let count_modes: Vec<Option<AccessMode>> = name_refs(&ext, "count")
            .iter()
            .map(|r| r.access_mode)
            .collect();
        assert!(
            count_modes.contains(&Some(AccessMode::Write)),
            "{lang}: box.count = 1 must be Write, got {count_modes:?}"
        );
        assert_eq!(
            count_modes
                .iter()
                .filter(|m| **m == Some(AccessMode::ReadWrite))
                .count(),
            3,
            "{lang}: +=, ++, -- must yield 3 ReadWrite entries, got {count_modes:?}"
        );
        assert!(
            count_modes.contains(&Some(AccessMode::Read)),
            "{lang}: return ... + box.count must be Read, got {count_modes:?}"
        );

        assert!(
            name_refs(&ext, "leftVal")
                .iter()
                .filter(|r| r.access_mode == Some(AccessMode::Write))
                .count()
                >= 2,
            "{lang}: array and object destructuring targets for leftVal must be Write"
        );
        assert!(
            name_refs(&ext, "rightVal")
                .iter()
                .filter(|r| r.access_mode == Some(AccessMode::Write))
                .count()
                >= 2,
            "{lang}: array and object destructuring targets for rightVal must be Write"
        );

        let shared_modes: Vec<Option<AccessMode>> = name_refs(&ext, "sharedState")
            .iter()
            .map(|r| r.access_mode)
            .collect();
        assert!(
            shared_modes.contains(&Some(AccessMode::Write)),
            "{lang}: sharedState = ... must recover Write, got {shared_modes:?}"
        );
        assert!(
            shared_modes.contains(&Some(AccessMode::ReadWrite)),
            "{lang}: sharedState++ must recover ReadWrite, got {shared_modes:?}"
        );
        assert!(
            shared_modes
                .iter()
                .filter(|m| **m == Some(AccessMode::Read))
                .count()
                >= 2,
            "{lang}: shadowed reads of sharedState must be recovered, got {shared_modes:?}"
        );
    }
}

#[test]
fn python_attribute_augmented_destructuring_global_and_nonlocal_recovery() {
    let src = r#"
COUNTER = 0

class Box:
    def mutate(self, pair):
        self.count = 1
        self.count += 2
        self.a, self.b = pair
        return self.count

def bump():
    global COUNTER
    COUNTER = COUNTER + 1
    COUNTER += 2
    return COUNTER

def outer():
    total = 0
    def inner():
        nonlocal total
        total = total + 1
        total += 5
        return total
    return inner()
"#;
    let ext = extract_treesitter("app.py", "python", src);
    assert_eq!(ext.unrecorded_access_sites, Some(0));
    assert_no_duplicate_name_spans(&ext);

    let count_modes: Vec<Option<AccessMode>> = name_refs(&ext, "count")
        .iter()
        .map(|r| r.access_mode)
        .collect();
    assert!(
        count_modes.contains(&Some(AccessMode::Write)),
        "self.count = 1 must be Write, got {count_modes:?}"
    );
    assert!(
        count_modes.contains(&Some(AccessMode::ReadWrite)),
        "self.count += 2 must be ReadWrite, got {count_modes:?}"
    );
    assert!(
        count_modes.contains(&Some(AccessMode::Read)),
        "return self.count must be Read, got {count_modes:?}"
    );

    assert!(name_refs(&ext, "a")
        .iter()
        .any(|r| r.access_mode == Some(AccessMode::Write)));
    assert!(name_refs(&ext, "b")
        .iter()
        .any(|r| r.access_mode == Some(AccessMode::Write)));

    let counter_modes: Vec<Option<AccessMode>> = name_refs(&ext, "COUNTER")
        .iter()
        .map(|r| r.access_mode)
        .collect();
    assert!(
        counter_modes.contains(&Some(AccessMode::Write)),
        "global COUNTER = ... must recover Write, got {counter_modes:?}"
    );
    assert!(
        counter_modes.contains(&Some(AccessMode::ReadWrite)),
        "global COUNTER += 2 must recover ReadWrite, got {counter_modes:?}"
    );
    assert!(
        counter_modes
            .iter()
            .filter(|m| **m == Some(AccessMode::Read))
            .count()
            >= 2,
        "global COUNTER reads must be recovered, got {counter_modes:?}"
    );

    let total_modes: Vec<Option<AccessMode>> = name_refs(&ext, "total")
        .iter()
        .map(|r| r.access_mode)
        .collect();
    assert!(
        total_modes.contains(&Some(AccessMode::Write)),
        "nonlocal total = ... must recover Write, got {total_modes:?}"
    );
    assert!(
        total_modes.contains(&Some(AccessMode::ReadWrite)),
        "nonlocal total += 5 must recover ReadWrite, got {total_modes:?}"
    );
    assert!(
        total_modes
            .iter()
            .filter(|m| **m == Some(AccessMode::Read))
            .count()
            >= 2,
        "nonlocal total reads must be recovered, got {total_modes:?}"
    );
}

#[test]
fn unclassified_sites_keep_none_increment_counter_and_emit_diagnostic() {
    // Opaque dereference assignment target (`*get_ptr() = 1`) cannot be
    // attributed to a statically named symbol/field.
    let rust_src = r#"
fn get_ptr() -> *mut i32 { std::ptr::null_mut() }
fn write_opaque() {
    unsafe {
        *get_ptr() = 1;
    }
}
"#;
    let ext = extract_treesitter("src/opaque.rs", "rust", rust_src);
    assert!(
        ext.unrecorded_access_sites.is_some_and(|n| n >= 1),
        "opaque mutation target must increment unrecorded_access_sites, got {:?}",
        ext.unrecorded_access_sites
    );
    assert!(
        ext.diagnostics
            .iter()
            .any(|d| d.contains("access site(s) could not be classified")),
        "expected diagnostic when unrecorded_access_sites > 0, got {:?}",
        ext.diagnostics
    );

    // Syntax error region in TypeScript: a Name ref inside an ERROR node stays
    // `access_mode: None` and is counted in `unrecorded_access_sites`, while a
    // valid read outside the error region is still classified as `Read`.
    let broken_ts = r#"
export function broken(obj: any) {
    @@@ obj.value = 1;
    return obj.ok;
}
"#;
    let ext_ts = extract_treesitter("src/broken.ts", "typescript", broken_ts);
    assert!(
        ext_ts.unrecorded_access_sites.is_some_and(|n| n >= 1),
        "ERROR region must increment unrecorded_access_sites, got {:?}",
        ext_ts.unrecorded_access_sites
    );
    assert!(
        name_refs(&ext_ts, "value")
            .iter()
            .any(|r| r.access_mode.is_none()),
        "Name reference inside ERROR region must keep access_mode: None, got {:?}",
        name_refs(&ext_ts, "value")
    );
    assert!(
        name_refs(&ext_ts, "ok")
            .iter()
            .any(|r| r.access_mode == Some(AccessMode::Read)),
        "valid read outside ERROR region must still be AccessMode::Read"
    );
    assert!(
        ext_ts
            .diagnostics
            .iter()
            .any(|d| d.contains("access site(s) could not be classified")),
        "expected diagnostic for broken TS file, got {:?}",
        ext_ts.diagnostics
    );
}

#[test]
fn non_priority_languages_leave_access_mode_and_counter_as_none() {
    let cases = [
        (
            "main.c",
            "c",
            "int g = 0; void f(int *p) { g = 1; *p = g; }",
        ),
        (
            "main.cpp",
            "cpp",
            "struct S { int x; }; void f(S& s) { s.x = 1; s.x += 2; }",
        ),
        (
            "Main.java",
            "java",
            "class Main { int x; void f() { this.x = 1; this.x += 2; } }",
        ),
        (
            "Main.kt",
            "kotlin",
            "class Main { var x = 0; fun f() { x = 1; x += 2 } }",
        ),
        (
            "Main.swift",
            "swift",
            "class Main { var x = 0; func f() { self.x = 1; self.x += 2 } }",
        ),
        ("main.R", "r", "f <- function(a) { b <- a + 1; b }"),
    ];

    for (path, lang, src) in cases {
        let ext = extract_treesitter(path, lang, src);
        assert_eq!(
            ext.unrecorded_access_sites, None,
            "non-priority language {lang} must keep unrecorded_access_sites == None"
        );
        for reference in &ext.references {
            assert_eq!(
                reference.access_mode, None,
                "non-priority language {lang} must keep access_mode == None (got {:?} on {})",
                reference.access_mode, reference.name
            );
        }
    }
}

#[test]
fn legacy_json_deserializes_none_and_durable_round_trip_preserves_access_modes() {
    // Legacy payload omitting `access_mode` and `unrecorded_access_sites`.
    let legacy_json = r#"{
        "file_path": "legacy.py",
        "language": "python",
        "content_hash": 42,
        "engine": {"TreeSitter": {"grammar": "python", "grammar_version": 14}},
        "parse_outcome": "Clean",
        "symbols": [],
        "imports": [],
        "calls": [],
        "exports": [],
        "references": [
            {
                "name": "count",
                "kind": "Name",
                "span": {"start_byte": 10, "end_byte": 15}
            }
        ],
        "diagnostics": []
    }"#;
    let legacy: Extraction =
        serde_json::from_str(legacy_json).expect("legacy Extraction JSON must deserialize");
    assert_eq!(legacy.unrecorded_access_sites, None);
    assert_eq!(legacy.references.len(), 1);
    assert_eq!(
        legacy.references[0].access_mode, None,
        "missing access_mode must stay None and never default to Read"
    );

    // Re-serializing legacy payload omits both optional None fields.
    let reserialized = serde_json::to_string(&legacy).expect("serialize legacy");
    assert!(!reserialized.contains("access_mode"));
    assert!(!reserialized.contains("unrecorded_access_sites"));

    // Modern priority-language extraction round-trips through for_durable_store() + serde_json.
    let src = "class C:\n    def f(self):\n        self.x = 1\n        self.x += 2\n        return self.x\n";
    let ext = extract_treesitter("c.py", "python", src);
    let durable = ext.for_durable_store();
    let json = serde_json::to_string(&durable).expect("serialize durable extraction");
    assert!(json.contains("\"read\""));
    assert!(json.contains("\"write\""));
    assert!(json.contains("\"read_write\""));
    assert!(json.contains("\"unrecorded_access_sites\":0"));

    let reloaded: Extraction = serde_json::from_str(&json).expect("deserialize durable extraction");
    assert_eq!(reloaded.unrecorded_access_sites, Some(0));
    let modes: Vec<Option<AccessMode>> = name_refs(&reloaded, "x")
        .iter()
        .map(|r| r.access_mode)
        .collect();
    assert!(modes.contains(&Some(AccessMode::Write)));
    assert!(modes.contains(&Some(AccessMode::ReadWrite)));
    assert!(modes.contains(&Some(AccessMode::Read)));
}
