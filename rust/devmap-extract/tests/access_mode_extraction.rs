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
/// v125 #425, v126 #424).
#[test]
fn extraction_schema_version_is_not_moved_by_access_mode() {
    assert_eq!(EXTRACTION_SCHEMA_VERSION, "127");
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
            receiver_chain: None,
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
            receiver_chain: None,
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
