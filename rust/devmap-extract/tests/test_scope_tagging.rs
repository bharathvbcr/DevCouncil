use devmap_extract::cache::{current_payload_identity, EXTRACTION_SCHEMA_VERSION};
use devmap_extract::extract_file;
use devmap_extract::model::{Extraction, SymbolKind};

fn is_scoped(ext: &devmap_extract::model::Extraction, name: &str) -> bool {
    ext.symbols
        .iter()
        .find(|s| s.name == name && s.kind != SymbolKind::File)
        .unwrap_or_else(|| {
            panic!(
                "symbol {name} not found in {:?}",
                ext.symbols
                    .iter()
                    .map(|s| (&s.name, &s.kind, s.is_test_scoped))
                    .collect::<Vec<_>>()
            )
        })
        .is_test_scoped
}

#[test]
fn rust_cfg_test_module_tags_helpers_structs_impls_and_nested_mods() {
    let src = r#"
pub fn prod_entry() -> i32 {
    prod_helper()
}

fn prod_helper() -> i32 {
    42
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestBuilder {
        value: i32,
    }

    impl TestBuilder {
        fn build(&self) -> i32 {
            self.value
        }
    }

    fn shared_helper() -> i32 {
        let b = TestBuilder { value: prod_helper() };
        b.build()
    }

    mod nested {
        pub fn deep_helper() -> i32 {
            1
        }
    }

    #[test]
    fn exercises_prod_helper() {
        assert_eq!(shared_helper() + nested::deep_helper(), 43);
    }
}
"#;
    let ext = extract_file("src/lib.rs", src);
    assert!(!is_scoped(&ext, "prod_entry"));
    assert!(!is_scoped(&ext, "prod_helper"));

    assert!(is_scoped(&ext, "TestBuilder"));
    assert!(is_scoped(&ext, "value"));
    assert!(is_scoped(&ext, "build"));
    assert!(is_scoped(&ext, "shared_helper"));
    assert!(is_scoped(&ext, "deep_helper"));
    assert!(is_scoped(&ext, "exercises_prod_helper"));
}

#[test]
fn rust_cfg_not_test_and_cfg_attr_are_not_test_scoped() {
    let src = r#"
#[cfg(not(test))]
pub fn prod_only() -> i32 {
    1
}

#[cfg(all(not(test), unix))]
fn unix_prod_only() -> i32 {
    2
}

#[cfg(any(test, feature = "extra"))]
fn shared_with_feature() -> i32 {
    3
}

#[cfg_attr(test, allow(dead_code))]
fn attr_only_in_test() -> i32 {
    4
}

#[cfg(all(test, feature = "extra"))]
fn gated_test_helper() -> i32 {
    5
}
"#;
    let ext = extract_file("src/cfg_guards.rs", src);
    assert!(!is_scoped(&ext, "prod_only"));
    assert!(!is_scoped(&ext, "unix_prod_only"));
    assert!(!is_scoped(&ext, "shared_with_feature"));
    assert!(!is_scoped(&ext, "attr_only_in_test"));
    assert!(is_scoped(&ext, "gated_test_helper"));
}

#[test]
fn rust_inner_cfg_test_attribute_tags_whole_file() {
    let src = r#"
#![cfg(test)]

fn file_level_helper() -> i32 {
    1
}

#[test]
fn test_something() {
    assert_eq!(file_level_helper(), 1);
}
"#;
    let ext = extract_file("src/test_support.rs", src);
    assert!(is_scoped(&ext, "file_level_helper"));
    assert!(is_scoped(&ext, "test_something"));
}

#[test]
fn rust_test_does_not_tag_the_production_function_of_the_same_name() {
    let prod = "pub fn parse_frame() -> i32 {\n    1\n}\n";
    let test = "mod tests {\n    #[tokio::test]\n    async fn parse_frame() {\n        fn nested() {}\n    }\n}\n";
    for (source, prod_start) in [
        (format!("{prod}{test}"), 0),
        (format!("{test}{prod}"), test.len()),
    ] {
        let ext = extract_file("src/frame.rs", &source);
        let scoped: Vec<_> = ext
            .symbols
            .iter()
            .filter(|s| s.kind == SymbolKind::Function)
            .map(|s| (s.span.start_byte == prod_start, s.is_test_scoped))
            .collect();
        assert_eq!(scoped.len(), 3, "{:?}", ext.symbols);
        assert!(
            scoped.iter().all(|(is_prod, scoped)| is_prod != scoped),
            "{:?}",
            ext.symbols
        );
    }
}

#[test]
fn test_files_and_inline_test_harnesses_are_tagged_across_languages() {
    let py_test_file = extract_file(
        "tests/test_widget.py",
        "def make_widget():\n    return 1\n\ndef test_widget():\n    assert make_widget() == 1\n",
    );
    assert!(is_scoped(&py_test_file, "make_widget"));
    assert!(is_scoped(&py_test_file, "test_widget"));

    let py_inline = extract_file(
        "pkg/widget.py",
        "def prod_fn():\n    return 1\n\ndef test_inline_check():\n    assert prod_fn() == 1\n",
    );
    assert!(!is_scoped(&py_inline, "prod_fn"));
    assert!(is_scoped(&py_inline, "test_inline_check"));

    let go_test_file = extract_file(
        "pkg/widget_test.go",
        "package pkg\n\nimport \"testing\"\n\nfunc helper() int { return 1 }\n\nfunc TestWidget(t *testing.T) { _ = helper() }\n",
    );
    assert!(is_scoped(&go_test_file, "helper"));
    assert!(is_scoped(&go_test_file, "TestWidget"));
}

#[test]
fn extraction_cache_round_trips_is_test_scoped_at_schema_v129() {
    // #522 stamped this rung 124 on its branch; the wave 5 merge takes 129.
    assert_eq!(EXTRACTION_SCHEMA_VERSION, "162");
    let (_, analyzer_version) = current_payload_identity("rust");
    assert!(
        analyzer_version.contains("162"),
        "analyzer_version should include schema v162: {analyzer_version}"
    );

    let src = r#"
fn prod_fn() -> i32 { 1 }
#[cfg(test)]
mod tests {
    fn helper() -> i32 { 2 }
}
"#;
    let ext = extract_file("src/cached.rs", src);
    assert!(!is_scoped(&ext, "prod_fn"));
    assert!(is_scoped(&ext, "helper"));

    let json = serde_json::to_string(&ext).expect("serialize extraction");
    let loaded: Extraction = serde_json::from_str(&json).expect("deserialize extraction");
    assert!(!is_scoped(&loaded, "prod_fn"));
    assert!(is_scoped(&loaded, "helper"));
}
