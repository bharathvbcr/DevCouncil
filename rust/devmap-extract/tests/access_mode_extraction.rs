use devmap_extract::cache::EXTRACTION_SCHEMA_VERSION;
use devmap_extract::extract_file;
use devmap_extract::model::{AccessMode, ExtractedReference, ReferenceKind, Span};
use serde::Deserialize;

/// Mirrors the vendored v30 `ExtractedReference` struct BEFORE `access_mode`
/// existed (no `deny_unknown_fields`). Older v30 readers must deserialize
/// payloads containing `access_mode` with zero serde errors.
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct ExtractedReferenceV30Reader {
    name: String,
    kind: ReferenceKind,
    span: Span,
    #[serde(default)]
    enclosing_symbol: Option<String>,
    #[serde(default)]
    assigned_to: Option<String>,
    #[serde(default)]
    receiver_expr: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct ExtractionV30Reader {
    file_path: String,
    language: String,
    references: Vec<ExtractedReferenceV30Reader>,
}

/// `access_mode` is an optional, skip-if-none field, so adding it moved no
/// extraction schema number; the pin tracks the number the other extractor
/// changes in this tree set (v121 #332, v122 #355, v123 #370, v124 #422,
/// v125 #425, v126 #424, v127 Rust path qualifiers).
#[test]
fn extraction_schema_version_is_not_moved_by_access_mode() {
    assert_eq!(EXTRACTION_SCHEMA_VERSION, "158");
}

#[test]
fn v30_reader_deserializes_payload_with_access_mode_without_error() {
    let mut extraction = extract_file("src/state.rs", "");
    extraction.references = vec![
        ExtractedReference {
            name: "count".to_string(),
            kind: ReferenceKind::Name,
            span: Span {
                start_byte: 10,
                end_byte: 15,
            },
            enclosing_symbol: Some("src/state.rs::Counter.inc".to_string()),
            assigned_to: None,
            receiver_expr: Some("self".to_string()),
            access_mode: Some(AccessMode::ReadWrite),
        },
        ExtractedReference {
            name: "enabled".to_string(),
            kind: ReferenceKind::Name,
            span: Span {
                start_byte: 20,
                end_byte: 27,
            },
            enclosing_symbol: Some("src/state.rs::Counter.inc".to_string()),
            assigned_to: None,
            receiver_expr: Some("self".to_string()),
            access_mode: None,
        },
    ];

    let json = serde_json::to_string(&extraction).expect("serialize extraction");
    assert!(
        json.contains(r#""access_mode":"read_write""#),
        "expected snake_case access_mode in JSON: {json}"
    );
    // `None` must be omitted via `skip_serializing_if = "Option::is_none"`.
    let parsed_value: serde_json::Value = serde_json::from_str(&json).unwrap();
    let refs = parsed_value["references"].as_array().unwrap();
    assert!(refs[0].get("access_mode").is_some());
    assert!(refs[1].get("access_mode").is_none());

    // Older v30 reader without `access_mode` field deserializes cleanly.
    let v30: ExtractionV30Reader =
        serde_json::from_str(&json).expect("v30 reader must ignore unknown access_mode field");
    assert_eq!(v30.references.len(), 2);
    assert_eq!(v30.references[0].name, "count");
    assert_eq!(v30.references[1].name, "enabled");
}

#[test]
fn pre_feature_payload_without_access_mode_deserializes_as_none_not_read() {
    let legacy_json = r#"{
        "name": "count",
        "kind": "Name",
        "span": { "start_byte": 1, "end_byte": 6 },
        "enclosing_symbol": "src/state.rs::inspect",
        "receiver_expr": "self"
    }"#;
    let parsed: ExtractedReference =
        serde_json::from_str(legacy_json).expect("deserialize legacy ExtractedReference");
    assert_eq!(
        parsed.access_mode, None,
        "missing access_mode must stay None (unrecorded), never default to Read"
    );
}

#[test]
fn access_mode_merge_combines_read_and_write_into_read_write() {
    assert_eq!(AccessMode::Read.merge(AccessMode::Read), AccessMode::Read);
    assert_eq!(
        AccessMode::Write.merge(AccessMode::Write),
        AccessMode::Write
    );
    assert_eq!(
        AccessMode::Read.merge(AccessMode::Write),
        AccessMode::ReadWrite
    );
    assert_eq!(
        AccessMode::Write.merge(AccessMode::Read),
        AccessMode::ReadWrite
    );
    assert_eq!(
        AccessMode::ReadWrite.merge(AccessMode::Read),
        AccessMode::ReadWrite
    );
}

#[test]
fn rust_extractor_classifies_read_write_and_read_write_member_accesses() {
    let source = r#"
struct Counter {
    count: i32,
    total: i32,
    nested: Inner,
}
struct Inner {
    flag: bool,
}
impl Counter {
    fn mutate(&mut self) -> i32 {
        self.count = 10;
        self.total += 1;
        self.nested.flag = true;
        self.count
    }
}
"#;
    let ext = extract_file("src/counter.rs", source);

    let modes_for = |name: &str| -> Vec<Option<AccessMode>> {
        ext.references
            .iter()
            .filter(|r| r.name == name && r.kind == ReferenceKind::Name)
            .map(|r| r.access_mode)
            .collect()
    };

    let count_modes = modes_for("count");
    assert!(
        count_modes.contains(&Some(AccessMode::Write)),
        "expected Write for `self.count = 10`, got {count_modes:?}"
    );
    assert!(
        count_modes.contains(&Some(AccessMode::Read)),
        "expected Read for `self.count`, got {count_modes:?}"
    );

    let total_modes = modes_for("total");
    assert_eq!(
        total_modes,
        vec![Some(AccessMode::ReadWrite)],
        "expected ReadWrite for `self.total += 1`"
    );

    // In `self.nested.flag = true`, `nested` is read and `flag` is written.
    let nested_modes = modes_for("nested");
    assert_eq!(
        nested_modes,
        vec![Some(AccessMode::Read)],
        "intermediate receiver `nested` in `self.nested.flag = true` must be Read"
    );
    let flag_modes = modes_for("flag");
    assert_eq!(
        flag_modes,
        vec![Some(AccessMode::Write)],
        "target field `flag` in `self.nested.flag = true` must be Write"
    );
}

#[test]
fn python_and_typescript_extractors_classify_access_modes() {
    let py_src = r#"
class State:
    def update(self):
        self.value = 42
        self.counter += 1
        return self.value
"#;
    let py_ext = extract_file("state.py", py_src);
    let py_value_modes: Vec<Option<AccessMode>> = py_ext
        .references
        .iter()
        .filter(|r| r.name == "value" && r.kind == ReferenceKind::Name)
        .map(|r| r.access_mode)
        .collect();
    assert!(py_value_modes.contains(&Some(AccessMode::Write)));
    assert!(py_value_modes.contains(&Some(AccessMode::Read)));
    let py_counter_modes: Vec<Option<AccessMode>> = py_ext
        .references
        .iter()
        .filter(|r| r.name == "counter" && r.kind == ReferenceKind::Name)
        .map(|r| r.access_mode)
        .collect();
    assert_eq!(py_counter_modes, vec![Some(AccessMode::ReadWrite)]);

    let ts_src = r#"
class State {
    value: number = 0;
    counter: number = 0;
    update() {
        this.value = 42;
        this.counter++;
        return this.value;
    }
}
"#;
    let ts_ext = extract_file("state.ts", ts_src);
    let ts_value_modes: Vec<Option<AccessMode>> = ts_ext
        .references
        .iter()
        .filter(|r| r.name == "value" && r.kind == ReferenceKind::Name)
        .map(|r| r.access_mode)
        .collect();
    assert!(ts_value_modes.contains(&Some(AccessMode::Write)));
    assert!(ts_value_modes.contains(&Some(AccessMode::Read)));
    let ts_counter_modes: Vec<Option<AccessMode>> = ts_ext
        .references
        .iter()
        .filter(|r| r.name == "counter" && r.kind == ReferenceKind::Name)
        .map(|r| r.access_mode)
        .collect();
    assert_eq!(ts_counter_modes, vec![Some(AccessMode::ReadWrite)]);
}

#[test]
fn explicit_declaration_languages_emit_write_read_write_and_read_for_module_globals() {
    let modes_for =
        |ext: &devmap_extract::model::Extraction, name: &str| -> Vec<Option<AccessMode>> {
            ext.references
                .iter()
                .filter(|r| r.name == name && r.kind == ReferenceKind::Name)
                .map(|r| r.access_mode)
                .collect()
        };

    // Go: package-level var mutated with `=`, `+=`, and subsequently read.
    let go_src = r#"
package main

var globalCount = 0

func bump() int {
	globalCount = 10
	globalCount += 5
	return globalCount
}
"#;
    let go_ext = extract_file("main.go", go_src);
    assert_eq!(
        modes_for(&go_ext, "globalCount"),
        vec![
            Some(AccessMode::Write),
            Some(AccessMode::ReadWrite),
            Some(AccessMode::Read),
        ],
        "Go bare global assignment, compound assignment, and subsequent read must all be emitted"
    );

    // Rust: module-level static mutated with `=`, `+=`, and subsequently read.
    let rust_src = r#"
static mut GLOBAL_COUNT: i32 = 0;

unsafe fn bump() -> i32 {
    GLOBAL_COUNT = 10;
    GLOBAL_COUNT += 5;
    GLOBAL_COUNT
}
"#;
    let rust_ext = extract_file("src/globals.rs", rust_src);
    assert_eq!(
        modes_for(&rust_ext, "GLOBAL_COUNT"),
        vec![
            Some(AccessMode::Write),
            Some(AccessMode::ReadWrite),
            Some(AccessMode::Read),
        ],
        "Rust bare static assignment, compound assignment, and subsequent read must all be emitted"
    );

    // TypeScript: module-level let mutated with `=`, `+=`, and subsequently read.
    let ts_src = r#"
let globalCount = 0;

export function bump(): number {
    globalCount = 10;
    globalCount += 5;
    return globalCount;
}
"#;
    let ts_ext = extract_file("src/globals.ts", ts_src);
    assert_eq!(
        modes_for(&ts_ext, "globalCount"),
        vec![
            Some(AccessMode::Write),
            Some(AccessMode::ReadWrite),
            Some(AccessMode::Read),
        ],
        "TypeScript bare global assignment, compound assignment, and subsequent read must all be emitted"
    );
}

#[test]
fn python_global_and_nonlocal_emit_mutations_while_local_assignment_still_shadows() {
    let modes_for = |ext: &devmap_extract::model::Extraction,
                     name: &str,
                     enclosing: &str|
     -> Vec<Option<AccessMode>> {
        ext.references
            .iter()
            .filter(|r| {
                r.name == name
                    && r.kind == ReferenceKind::Name
                    && r.enclosing_symbol.as_deref() == Some(enclosing)
            })
            .map(|r| r.access_mode)
            .collect()
    };

    let py_src = r#"
GLOBAL_COUNT = 0

def mutate_global():
    global GLOBAL_COUNT
    GLOBAL_COUNT = 10
    GLOBAL_COUNT += 1
    return GLOBAL_COUNT

def shadow_local():
    GLOBAL_COUNT = 42
    return GLOBAL_COUNT

def outer():
    shared = 0
    def inner():
        nonlocal shared
        shared = 1
        shared += 2
        return shared
    return inner
"#;
    let py_ext = extract_file("globals.py", py_src);

    // Module-level `GLOBAL_COUNT = 0` must not emit a self-reference.
    let module_refs: Vec<_> = py_ext
        .references
        .iter()
        .filter(|r| {
            r.name == "GLOBAL_COUNT"
                && r.kind == ReferenceKind::Name
                && r.enclosing_symbol.as_deref() == Some("globals.py")
        })
        .collect();
    assert!(
        module_refs.is_empty(),
        "module-level `GLOBAL_COUNT = 0` must stay defining with no self-reference: {module_refs:?}"
    );

    // Inside `mutate_global`: `global GLOBAL_COUNT` directive is skipped;
    // `= 10` is Write, `+= 1` is ReadWrite, `return GLOBAL_COUNT` is Read.
    assert_eq!(
        modes_for(&py_ext, "GLOBAL_COUNT", "globals.py::mutate_global"),
        vec![
            Some(AccessMode::Write),
            Some(AccessMode::ReadWrite),
            Some(AccessMode::Read),
        ],
        "Python `global` target must emit Write, ReadWrite, and Read without a false read on `global`"
    );

    // Inside `shadow_local`: without `global`, assignment binds a local and
    // shadows the subsequent read.
    assert_eq!(
        modes_for(&py_ext, "GLOBAL_COUNT", "globals.py::shadow_local"),
        vec![],
        "Python assignment without `global` must remain a shadowing local"
    );

    // Inside `inner`: `nonlocal shared` directive is skipped; mutations and
    // read are emitted.
    let inner_refs: Vec<Option<AccessMode>> = py_ext
        .references
        .iter()
        .filter(|r| r.name == "shared" && r.kind == ReferenceKind::Name)
        .map(|r| r.access_mode)
        .collect();
    assert_eq!(
        inner_refs,
        vec![
            Some(AccessMode::Write),
            Some(AccessMode::ReadWrite),
            Some(AccessMode::Read),
        ],
        "Python `nonlocal` target must emit Write, ReadWrite, and Read without a false read on `nonlocal`"
    );
}

#[test]
fn swift_property_writes_and_go_compound_assignments_classify_access_mode() {
    let modes_for =
        |ext: &devmap_extract::model::Extraction, name: &str| -> Vec<Option<AccessMode>> {
            ext.references
                .iter()
                .filter(|r| r.name == name && r.kind == ReferenceKind::Name)
                .map(|r| r.access_mode)
                .collect()
        };

    // Swift: `assignment` uses `target` wrapping `directly_assignable_expression`.
    let swift_src = r#"
class Counter {
    var count: Int = 0
    var total: Int = 0

    func update() -> Int {
        self.count = 10
        self.total += 1
        return self.count
    }
}
"#;
    let swift_ext = extract_file("Counter.swift", swift_src);
    assert_eq!(
        modes_for(&swift_ext, "count"),
        vec![Some(AccessMode::Write), Some(AccessMode::Read)],
        "Swift `self.count = 10` must be Write and `return self.count` must be Read"
    );
    assert_eq!(
        modes_for(&swift_ext, "total"),
        vec![Some(AccessMode::ReadWrite)],
        "Swift `self.total += 1` must be ReadWrite"
    );

    // Go: `assignment_statement` handles both `=` (including multi-target) and `+=`.
    let go_src = r#"
package counter

type Counter struct {
	count int
	total int
	other int
}

func (c *Counter) Update() int {
	c.count, c.other = 10, 20
	c.total += 1
	return c.count
}
"#;
    let go_ext = extract_file("counter.go", go_src);
    assert_eq!(
        modes_for(&go_ext, "count"),
        vec![Some(AccessMode::Write), Some(AccessMode::Read)],
        "Go multi-target `c.count, c.other = 10, 20` must classify `count` as Write and return as Read"
    );
    assert_eq!(
        modes_for(&go_ext, "other"),
        vec![Some(AccessMode::Write)],
        "Go multi-target `c.count, c.other = 10, 20` must classify `other` as Write"
    );
    assert_eq!(
        modes_for(&go_ext, "total"),
        vec![Some(AccessMode::ReadWrite)],
        "Go compound `c.total += 1` must be ReadWrite"
    );
}

/// The recorded modes of every value reference to `name`, in source order.
fn access_modes(path: &str, source: &str, name: &str) -> Vec<AccessMode> {
    let mut references: Vec<_> = extract_file(path, source)
        .references
        .into_iter()
        .filter(|r| r.name == name && r.kind == ReferenceKind::Name)
        .collect();
    references.sort_by_key(|r| r.span.start_byte);
    references
        .into_iter()
        .map(|r| r.access_mode.expect("a value reference records its mode"))
        .collect()
}

use AccessMode::{Read, ReadWrite, Write};

#[test]
fn rust_destructuring_assignment_targets_are_writes() {
    let source = r#"
static mut A: i32 = 0;
static mut B: i32 = 0;
struct State { count: i32, total: i32 }
fn update(s: &mut State) {
    unsafe {
        (A, s.count) = (1, 2);
        [s.total, (B, _)] = [3, (4, 5)];
        let pair = (A, [B]);
    }
}
"#;
    let modes = |name| access_modes("src/lib.rs", source, name);
    assert_eq!(modes("A"), [Write, Read]);
    assert_eq!(modes("B"), [Write, Read]);
    assert_eq!(modes("count"), [Write]);
    assert_eq!(modes("total"), [Write]);
}

#[test]
fn rust_destructuring_reads_on_the_right_side_stay_reads() {
    let source = r#"
struct State { count: i32, total: i32 }
fn swap(s: &mut State, o: &State) {
    (s.count, s.total) = (o.total, o.count);
}
"#;
    assert_eq!(access_modes("src/lib.rs", source, "count"), [Write, Read]);
    assert_eq!(access_modes("src/lib.rs", source, "total"), [Write, Read]);
}

#[test]
fn rust_mut_borrows_are_read_writes() {
    let source = r#"
static mut COUNTER: i32 = 0;
struct State { count: i32, inner: Inner }
struct Inner { flag: bool }
fn update(s: &mut State) {
    bump(&mut s.count);
    look(&s.count);
    bump(&mut (s.count));
    // The tuple is a temporary; its elements are only read.
    pair(&mut (s.count, 1));
    set(&mut s.inner.flag);
    unsafe { bump(&mut COUNTER); }
}
"#;
    let modes = |name| access_modes("src/lib.rs", source, name);
    assert_eq!(modes("count"), [ReadWrite, Read, ReadWrite, Read]);
    assert_eq!(modes("flag"), [ReadWrite]);
    assert_eq!(modes("inner"), [Read]);
    assert_eq!(modes("COUNTER"), [ReadWrite]);
}

#[test]
fn python_destructuring_and_loop_targets_are_writes() {
    let source = r#"
A = 0
B = 0
C = 0

def update(self, rows):
    global A, B, C
    (A, self.x) = 1, 2
    [self.y, (B, *self.rest)] = rows
    for C, self.z in rows:
        print(C)
    return A, [B]
"#;
    let modes = |name| access_modes("state.py", source, name);
    assert_eq!(modes("A"), [Write, Read]);
    assert_eq!(modes("B"), [Write, Read]);
    assert_eq!(modes("C"), [Write, Read]);
    for member in ["x", "y", "rest", "z"] {
        assert_eq!(modes(member), [Write], "{member}");
    }
}

#[test]
fn a_python_loop_target_without_global_still_binds_a_local() {
    let source = "C = 0\n\ndef f(rows):\n    for C in rows:\n        print(C)\n";
    assert!(access_modes("state.py", source, "C").is_empty());
}

#[test]
fn javascript_family_destructuring_assignment_targets_are_writes() {
    let source = r#"
let first = 0;
let second = 0;
let fallback = 0;
let key = "k";
let rest = [];
function update(obj, arr) {
    [first, obj.a, ...rest] = arr;
    ({ first, renamed: second, nested: { deep: obj.b } } = obj);
    ({ first = fallback, [key]: second = fallback } = obj);
    return first + second;
}
"#;
    for path in ["state.js", "state.ts", "state.tsx"] {
        let modes = |name| access_modes(path, source, name);
        assert_eq!(modes("first"), [Write, Write, Write, Read], "{path}");
        assert_eq!(modes("second"), [Write, Write, Read], "{path}");
        assert_eq!(modes("rest"), [Write], "{path}");
        assert_eq!(modes("a"), [Write], "{path}");
        assert_eq!(modes("b"), [Write], "{path}");
        // A default value and a computed key are evaluated, not assigned.
        assert_eq!(modes("fallback"), [Read, Read], "{path}");
        assert_eq!(modes("key"), [Read], "{path}");
    }
}

#[test]
fn javascript_family_shorthand_declarations_emit_no_reference() {
    let source = r#"
let shared = 0;
function parameter({ shared }) { return 1; }
const arrow = ({ shared }) => 1;
function declared(obj, rows) {
    const { shared } = obj;
    for (const { shared } of rows) { obj.use(); }
    try { obj.use(); } catch ({ shared }) { obj.use(); }
}
"#;
    for path in ["state.js", "state.ts", "state.tsx"] {
        assert!(access_modes(path, source, "shared").is_empty(), "{path}");
    }
}

#[test]
fn javascript_family_loop_targets_without_a_declaration_are_writes() {
    let source = r#"
let item = 0;
let name = "";
function assigns(obj, rows) {
    for (item of rows) { obj.use(item); }
    for (obj.cursor in rows) { obj.use(); }
    for ({ name } of rows) { obj.use(name); }
}
function declares(obj, rows) {
    for (const item of rows) { obj.use(item); }
    for (let { name } of rows) { obj.use(name); }
}
"#;
    for path in ["state.js", "state.ts", "state.tsx"] {
        let modes = |name| access_modes(path, source, name);
        assert_eq!(modes("item"), [Write, Read], "{path}");
        assert_eq!(modes("cursor"), [Write], "{path}");
        assert_eq!(modes("name"), [Write, Read], "{path}");
    }
}

#[test]
fn go_range_targets_without_a_declaration_are_writes() {
    let source = r#"
package p

var index int

type State struct{ last int }

func assigns(s *State, xs []int) int {
	for index, s.last = range xs {
		use(index)
	}
	return s.last
}

func declares(xs []int) {
	for index := range xs {
		use(index)
	}
}

func local(xs []int) {
	var index int
	for index = range xs {
		use(index)
	}
}
"#;
    assert_eq!(access_modes("main.go", source, "index"), [Write, Read]);
    assert_eq!(access_modes("main.go", source, "last"), [Write, Read]);
}
