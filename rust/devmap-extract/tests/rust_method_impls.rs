use devmap_extract::cache::EXTRACTION_SCHEMA_VERSION;
use devmap_extract::extract_file;
use devmap_extract::model::{Extraction, RustImplKind, RustMethodImpl, RustScopeFacts, SymbolKind};

fn scope_facts(source: &str) -> RustScopeFacts {
    extract_file("src/lib.rs", source)
        .rust_scope_facts
        .expect("scope facts")
}

#[test]
fn method_impls_record_inherent_pathed_trait_trait_decl_and_generic_pathed_owner() {
    let source = r#"
pub trait Tr {
    fn req(&self);
    fn def(&self) {}
}

pub struct Store<T>(T);

impl<T> Store<T> {
    pub fn new(v: T) -> Self { Self(v) }
}

impl<T> m::Store<T> {
    pub fn from_mod() {}
}

impl<T> crate::m::Tr<T> for m::Store<T> {
    fn apply(&self) {}
}

pub mod outer {
    pub mod inner {
        pub struct Local;
        impl Local {
            pub fn run(&self) {}
        }
    }
}

pub fn with_guard() {
    struct Guard;
    impl Guard {
        fn close(&self) {}
    }
}
"#;

    let extraction = extract_file("src/lib.rs", source);
    let facts = extraction.rust_scope_facts.as_ref().expect("scope facts");

    let summary: Vec<(&str, &str, &RustImplKind, &str)> = facts
        .method_impls
        .iter()
        .map(|m| {
            (
                m.owner.as_str(),
                m.method_name.as_str(),
                &m.kind,
                m.module.as_str(),
            )
        })
        .collect();

    assert!(
        summary.contains(&("Tr", "req", &RustImplKind::TraitDecl, "")),
        "{summary:?}"
    );
    assert!(
        summary.contains(&("Tr", "def", &RustImplKind::TraitDecl, "")),
        "{summary:?}"
    );
    assert!(
        summary.contains(&("Store", "new", &RustImplKind::Inherent, "")),
        "{summary:?}"
    );
    assert!(
        summary.contains(&("m::Store", "from_mod", &RustImplKind::Inherent, "")),
        "{summary:?}"
    );
    assert!(
        summary.contains(&(
            "m::Store",
            "apply",
            &RustImplKind::TraitImpl {
                trait_path: "crate::m::Tr".to_string(),
            },
            ""
        )),
        "{summary:?}"
    );
    assert!(
        summary.contains(&("Local", "run", &RustImplKind::Inherent, "outer::inner")),
        "{summary:?}"
    );
    assert!(
        summary.contains(&("with_guard.Guard", "close", &RustImplKind::Inherent, "")),
        "{summary:?}"
    );

    // Alignment check: every recorded method's owner matches the Method symbol's
    // `parent_symbol` suffix (`src/lib.rs::<owner>`).
    for impl_entry in &facts.method_impls {
        let matching = extraction.symbols.iter().find(|sym| {
            sym.kind == SymbolKind::Method
                && sym.name == impl_entry.method_name
                && sym.span.start_byte == impl_entry.span.start_byte
                && sym.span.end_byte == impl_entry.span.end_byte
        });
        let sym = matching.unwrap_or_else(|| panic!("missing Method symbol for {impl_entry:?}"));
        let expected_parent = format!("src/lib.rs::{}", impl_entry.owner);
        assert_eq!(
            sym.parent_symbol.as_deref(),
            Some(expected_parent.as_str()),
            "owner mismatch for {impl_entry:?}"
        );
    }
}

#[test]
fn method_impls_survive_durable_store_and_old_payloads_default_empty() {
    assert_eq!(EXTRACTION_SCHEMA_VERSION, "102");

    let source = "impl crate::m::Tr for m::Store<i32> { fn run(&self) {} }\n";
    let extraction = extract_file("src/lib.rs", source);
    let expected: Vec<RustMethodImpl> = extraction
        .rust_scope_facts
        .as_ref()
        .expect("scope facts")
        .method_impls
        .clone();
    assert_eq!(expected.len(), 1);

    let durable = extraction.for_durable_store();
    let json = serde_json::to_string(&durable).expect("serialize durable");
    let reloaded: Extraction = serde_json::from_str(&json).expect("deserialize durable");
    let reloaded_impls = reloaded
        .rust_scope_facts
        .as_ref()
        .expect("reloaded scope facts")
        .method_impls
        .clone();
    assert_eq!(reloaded_impls, expected);

    // Simulate a schema-102 payload written before `method_impls` existed.
    let mut legacy_value = serde_json::to_value(&durable).expect("to_value");
    legacy_value["rust_scope_facts"]
        .as_object_mut()
        .expect("scope facts object")
        .remove("method_impls");
    let legacy: Extraction = serde_json::from_value(legacy_value).expect("deserialize legacy");
    assert!(legacy
        .rust_scope_facts
        .expect("legacy scope facts")
        .method_impls
        .is_empty());
}

#[test]
fn cfg_attr_is_kept_out_of_cfg_spans_while_cfg_remains_gated() {
    let source = r#"
#[cfg(feature = "x")]
use a::b;

#[cfg (feature = "y")]
fn gated() {}

#[ cfg(unix) ]
impl S {
    fn unix_only(&self) {}
}

#[cfg(test)]
mod tests {}

#[cfg_attr(feature = "x", allow(unused))]
use c::d;

#[cfg_attr(docsrs, doc(cfg(feature = "x")))]
fn docs_cfg_attr() {}

#[cfg_attr(test, allow(dead_code))]
impl S {
    fn always_compiled(&self) {}
}

#[cfg_attr(all(), allow(unused))]
mod always_mod {}
"#;

    let facts = scope_facts(source);
    let spans = &facts.cfg_spans;
    let attr_spans = &facts.cfg_attr_spans;
    let in_spans = |haystack: &[(usize, usize)], needle: &str| {
        let pos = source.find(needle).unwrap();
        haystack
            .iter()
            .any(|(start, end)| *start <= pos && pos < *end)
    };

    assert!(
        in_spans(spans, "use a::b"),
        "cfg use must be in cfg_spans: {spans:?}"
    );
    assert!(
        in_spans(spans, "fn gated"),
        "spaced cfg fn must be in cfg_spans: {spans:?}"
    );
    assert!(
        in_spans(spans, "impl S {\n    fn unix_only"),
        "spaced cfg impl must be in cfg_spans: {spans:?}"
    );
    assert!(
        in_spans(spans, "mod tests"),
        "cfg mod must be in cfg_spans: {spans:?}"
    );

    assert!(
        !in_spans(spans, "use c::d"),
        "cfg_attr must not poison cfg_spans on use: {spans:?}"
    );
    assert!(
        !in_spans(spans, "fn docs_cfg_attr"),
        "cfg_attr must not poison cfg_spans on fn: {spans:?}"
    );
    assert!(
        !in_spans(spans, "impl S {\n    fn always_compiled"),
        "cfg_attr must not poison cfg_spans on impl: {spans:?}"
    );
    assert!(
        !in_spans(spans, "mod always_mod"),
        "cfg_attr must not poison cfg_spans on mod: {spans:?}"
    );
    assert!(
        in_spans(attr_spans, "use c::d"),
        "cfg_attr use must be recorded separately in cfg_attr_spans: {attr_spans:?}"
    );
    assert!(
        in_spans(attr_spans, "fn docs_cfg_attr"),
        "cfg_attr fn must be recorded separately in cfg_attr_spans: {attr_spans:?}"
    );
}
