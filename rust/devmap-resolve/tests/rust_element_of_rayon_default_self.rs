//! Tests for Rust `LocalBinding.element_of` (field/chain loops & iterator
//! closures), Rayon `par_iter*`, `#[derive(Default)]` `T::default()`, and
//! `let mut s = Self { .. }` receiver typing.

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::model::{ResolutionResult, ResolvedEdge};
use devmap_resolve::Resolver;

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

fn has_edge(result: &ResolutionResult, source_symbol: &str, target_symbol: &str) -> bool {
    result
        .edges
        .iter()
        .any(|e| e.source_symbol == source_symbol && e.target_symbol == target_symbol)
}

fn edges_from<'a>(result: &'a ResolutionResult, source_symbol: &str) -> Vec<&'a ResolvedEdge> {
    result
        .edges
        .iter()
        .filter(|e| e.source_symbol == source_symbol)
        .collect()
}

#[test]
fn rust_for_loop_over_struct_field_resolves_field_and_method_edges() {
    let src = r#"
pub struct ExtractedCall {
    pub callee_name: String,
}

impl ExtractedCall {
    pub fn validate(&self) -> bool { true }
}

pub struct Extraction {
    pub calls: Vec<ExtractedCall>,
}

pub fn inspect(ext: &Extraction) {
    for call in &ext.calls {
        let _ = &call.callee_name;
        call.validate();
    }
}
"#;
    let result = resolve(&[("inspect.rs", src)]);
    let caller = "inspect.rs::inspect";
    assert!(
        has_edge(&result, caller, "inspect.rs::ExtractedCall.callee_name"),
        "expected field edge to ExtractedCall.callee_name; edges={:?}",
        edges_from(&result, caller)
    );
    assert!(
        has_edge(&result, caller, "inspect.rs::ExtractedCall.validate"),
        "expected method edge to ExtractedCall.validate; edges={:?}",
        edges_from(&result, caller)
    );
}

#[test]
fn rust_rayon_par_iter_closure_chaining_into_field_loop_resolves_edges() {
    let src = r#"
pub struct ExtractedCall {
    pub callee_name: String,
}

impl ExtractedCall {
    pub fn check(&self) {}
}

pub struct Extraction {
    pub file_path: String,
    pub calls: Vec<ExtractedCall>,
}

pub fn resolve_pass(extractions: &[Extraction]) {
    let _: Vec<()> = extractions
        .par_iter()
        .map(|ext| {
            let _ = &ext.file_path;
            for call in &ext.calls {
                let _ = &call.callee_name;
                call.check();
            }
        })
        .collect();
}

pub fn resolve_mut(extractions: &mut Vec<Extraction>) {
    extractions.par_iter_mut().for_each(|ext| {
        let _ = &ext.file_path;
    });
}

pub fn resolve_owned(extractions: Vec<Extraction>) {
    extractions.into_par_iter().for_each(|ext| {
        let _ = &ext.file_path;
    });
}
"#;
    let result = resolve(&[("resolve_all.rs", src)]);
    let caller = "resolve_all.rs::resolve_pass";
    assert!(
        has_edge(&result, caller, "resolve_all.rs::Extraction.file_path"),
        "expected par_iter closure param `ext` to resolve Extraction.file_path; edges={:?}",
        edges_from(&result, caller)
    );
    assert!(
        has_edge(&result, caller, "resolve_all.rs::Extraction.calls"),
        "expected par_iter closure param `ext` to resolve Extraction.calls; edges={:?}",
        edges_from(&result, caller)
    );
    assert!(
        has_edge(&result, caller, "resolve_all.rs::ExtractedCall.callee_name"),
        "expected nested field loop `for call in &ext.calls` to resolve ExtractedCall.callee_name; edges={:?}",
        edges_from(&result, caller)
    );
    assert!(
        has_edge(&result, caller, "resolve_all.rs::ExtractedCall.check"),
        "expected nested field loop `for call in &ext.calls` to resolve ExtractedCall.check; edges={:?}",
        edges_from(&result, caller)
    );
    assert!(
        has_edge(
            &result,
            "resolve_all.rs::resolve_mut",
            "resolve_all.rs::Extraction.file_path"
        ),
        "expected par_iter_mut closure param to resolve Extraction.file_path"
    );
    assert!(
        has_edge(
            &result,
            "resolve_all.rs::resolve_owned",
            "resolve_all.rs::Extraction.file_path"
        ),
        "expected into_par_iter closure param to resolve Extraction.file_path"
    );
}

#[test]
fn rust_nested_element_of_field_par_iter_into_field_loop_resolves_edges() {
    let src = r#"
pub struct Item {
    pub label: String,
}

impl Item {
    pub fn touch(&self) {}
}

pub struct Batch {
    pub items: Vec<Item>,
}

pub struct Pipeline {
    pub batches: Vec<Batch>,
}

impl Pipeline {
    pub fn run(&self) {
        self.batches
            .par_iter()
            .filter(|b| !b.items.is_empty())
            .for_each(|batch| {
                for item in &batch.items {
                    let _ = &item.label;
                    item.touch();
                }
            });
    }
}
"#;
    let result = resolve(&[("pipeline.rs", src)]);
    let caller = "pipeline.rs::Pipeline.run";
    assert!(
        has_edge(&result, caller, "pipeline.rs::Batch.items"),
        "expected Batch.items; edges={:?}",
        edges_from(&result, caller)
    );
    assert!(
        has_edge(&result, caller, "pipeline.rs::Item.label"),
        "expected Item.label; edges={:?}",
        edges_from(&result, caller)
    );
    assert!(
        has_edge(&result, caller, "pipeline.rs::Item.touch"),
        "expected Item.touch; edges={:?}",
        edges_from(&result, caller)
    );
}

#[test]
fn rust_derived_default_local_resolves_field_and_method_edges() {
    let src = r#"
#[derive(Default)]
pub struct JavaFacts {
    pub count: usize,
}

impl JavaFacts {
    pub fn bump(&mut self) {
        self.count += 1;
    }
}

pub fn collect_java_facts() -> JavaFacts {
    let mut facts = JavaFacts::default();
    facts.count = 1;
    facts.bump();
    facts
}
"#;
    let result = resolve(&[("java_facts.rs", src)]);
    let caller = "java_facts.rs::collect_java_facts";
    assert!(
        has_edge(&result, caller, "java_facts.rs::JavaFacts.count"),
        "expected JavaFacts::default() local to resolve JavaFacts.count; edges={:?}",
        edges_from(&result, caller)
    );
    assert!(
        has_edge(&result, caller, "java_facts.rs::JavaFacts.bump"),
        "expected JavaFacts::default() local to resolve JavaFacts.bump; edges={:?}",
        edges_from(&result, caller)
    );
}

#[test]
fn rust_self_struct_literal_in_impl_resolves_field_and_method_edges() {
    let src = r#"
pub struct RustFileScope {
    pub depth: usize,
}

impl RustFileScope {
    pub fn record_legacy_visibility(&mut self) {}

    pub fn build() -> Self {
        let mut scope = Self { depth: 0 };
        scope.depth = 1;
        scope.record_legacy_visibility();
        scope
    }
}
"#;
    let result = resolve(&[("rust_site_scope.rs", src)]);
    let caller = "rust_site_scope.rs::RustFileScope.build";
    assert!(
        has_edge(&result, caller, "rust_site_scope.rs::RustFileScope.depth"),
        "expected `let mut scope = Self {{ .. }}` to resolve RustFileScope.depth; edges={:?}",
        edges_from(&result, caller)
    );
    assert!(
        has_edge(
            &result,
            caller,
            "rust_site_scope.rs::RustFileScope.record_legacy_visibility"
        ),
        "expected `let mut scope = Self {{ .. }}` to resolve RustFileScope.record_legacy_visibility; edges={:?}",
        edges_from(&result, caller)
    );
}

#[test]
fn rust_field_loop_through_arc_slice_array_and_item_preserving_adapters() {
    let src = r#"
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::sync::Arc;

pub struct Entry {
    pub id: u32,
}

pub struct Holder<'a> {
    pub arc_vec: Arc<Vec<Entry>>,
    pub deque: VecDeque<Entry>,
    pub hset: HashSet<Entry>,
    pub bset: BTreeSet<Entry>,
    pub slice: &'a [Entry],
    pub array: [Entry; 2],
}

pub fn walk(h: &Holder<'_>) {
    for e in h.arc_vec.iter().filter(|x| x.id > 0).rev() {
        let _ = e.id;
    }
    for e in &h.deque {
        let _ = e.id;
    }
    for e in &h.hset {
        let _ = e.id;
    }
    for e in &h.bset {
        let _ = e.id;
    }
    for e in h.slice.iter() {
        let _ = e.id;
    }
    for e in &h.array {
        let _ = e.id;
    }
}
"#;
    let result = resolve(&[("holder.rs", src)]);
    let caller = "holder.rs::walk";
    let entry_id_edges = result
        .edges
        .iter()
        .filter(|e| e.source_symbol == caller && e.target_symbol == "holder.rs::Entry.id")
        .count();
    assert!(
        entry_id_edges >= 1,
        "expected Entry.id edges across collection wrappers; edges={:?}",
        edges_from(&result, caller)
    );
}

#[test]
fn rust_shadowed_local_does_not_leak_outer_type_into_field_loop() {
    let src = r#"
pub struct Item {
    pub secret: u32,
}

pub struct Container {
    pub items: Vec<Item>,
}

fn opaque() -> i32 { 0 }

pub fn shadowed(c: &Container) {
    let c = opaque();
    for item in &c.items {
        let _ = item.secret;
    }
}
"#;
    let result = resolve(&[("shadow.rs", src)]);
    assert!(
        !has_edge(&result, "shadow.rs::shadowed", "shadow.rs::Item.secret"),
        "shadowed local must not inherit outer parameter type into field loop"
    );
}

#[test]
fn rust_hashmap_iteration_does_not_unwrap_key_or_value() {
    let src = r#"
use std::collections::HashMap;

pub struct Val {
    pub flag: bool,
}

pub struct Store {
    pub entries: HashMap<String, Val>,
}

pub fn scan(s: &Store) {
    for kv in &s.entries {
        let _ = kv.flag;
    }
}
"#;
    let result = resolve(&[("map.rs", src)]);
    assert!(
        !has_edge(&result, "map.rs::scan", "map.rs::Val.flag"),
        "HashMap iteration must not unwrap into value type"
    );
}

#[test]
fn rust_map_transformed_chain_stops_peeling_element_of() {
    let src = r#"
pub struct Item {
    pub tag: String,
}

pub struct Bag {
    pub items: Vec<Item>,
}

pub fn transformed(b: &Bag) {
    b.items
        .iter()
        .map(|i| i.tag.len())
        .for_each(|x| {
            let _ = x.tag;
        });
}
"#;
    let result = resolve(&[("mapped.rs", src)]);
    let tag_edges = result
        .edges
        .iter()
        .filter(|e| {
            e.source_symbol == "mapped.rs::transformed" && e.target_symbol == "mapped.rs::Item.tag"
        })
        .count();
    // Only `i.tag` inside `.map(|i| ...)` should resolve; `x.tag` after `.map(...)` must NOT resolve.
    // Note: edges may be deduplicated per (source, target), so check that `x` has no element_of in extraction!
    let ext = extract_file("mapped.rs", src);
    let x_binding = ext.local_bindings.iter().find(|b| b.name == "x");
    assert!(
        x_binding.is_none_or(|b| b.element_of.is_none() && b.declared_type.is_none()),
        "closure param after `.map(...)` must not carry element_of or declared_type: {x_binding:?}"
    );
    let _ = tag_edges;
}

#[test]
fn rust_self_struct_literal_outside_impl_abstains() {
    let src = r#"
pub struct Orphan {
    pub x: u32,
}

pub fn free_fn() {
    let s = Self { x: 1 };
    let _ = s.x;
}
"#;
    let result = resolve(&[("orphan.rs", src)]);
    assert!(
        !has_edge(&result, "orphan.rs::free_fn", "orphan.rs::Orphan.x"),
        "`Self {{ .. }}` outside an impl block must abstain"
    );
}

#[test]
fn rust_default_with_try_operator_and_external_default_abstain() {
    let src = r#"
use external_crate::ExternalCfg;

#[derive(Default)]
pub struct LocalCfg {
    pub port: u16,
}

pub fn check_try() -> Result<(), ()> {
    let cfg = LocalCfg::default()?;
    let _ = cfg.port;
    let ext = ExternalCfg::default();
    let _ = ext.port;
    Ok(())
}
"#;
    let result = resolve(&[("defaults.rs", src)]);
    assert!(
        !has_edge(
            &result,
            "defaults.rs::check_try",
            "defaults.rs::LocalCfg.port"
        ),
        "`T::default()?` must be excluded from the derived Default fallback"
    );
}

#[test]
fn rust_option_and_result_in_element_of_do_not_unwrap() {
    let src = r#"
pub struct Payload {
    pub bytes: usize,
}

pub struct Envelope {
    pub maybe: Option<Payload>,
    pub res: Result<Payload, String>,
}

pub fn iterate_non_collections(env: &Envelope) {
    for p in &env.maybe {
        let _ = p.bytes;
    }
    for p in &env.res {
        let _ = p.bytes;
    }
}
"#;
    let result = resolve(&[("non_coll.rs", src)]);
    assert!(
        !has_edge(
            &result,
            "non_coll.rs::iterate_non_collections",
            "non_coll.rs::Payload.bytes"
        ),
        "Option<T> and Result<T, E> must never be unwrapped inside element_of resolution"
    );
}

#[test]
fn rust_later_untyped_rebind_does_not_poison_earlier_par_iter_field_loop() {
    let src = r#"
pub struct ExtractedCall {
    pub callee_name: String,
}

pub struct Extraction {
    pub file_path: String,
    pub calls: Vec<ExtractedCall>,
}

pub fn resolve_pass(extractions: &[Extraction]) {
    let per_file: Vec<usize> = extractions
        .par_iter()
        .map(|ext| {
            let _ = &ext.file_path;
            for call in &ext.calls {
                let _ = &call.callee_name;
            }
            0
        })
        .collect();
    for (ext, _) in extractions.iter().zip(&per_file) {
        let _ = &ext.file_path;
    }
}
"#;
    let result = resolve(&[("rebind.rs", src)]);
    let caller = "rebind.rs::resolve_pass";
    assert!(
        has_edge(&result, caller, "rebind.rs::ExtractedCall.callee_name"),
        "later untyped `for (ext, _) in ...zip(...)` must not poison earlier `for call in &ext.calls`; edges={:?}",
        edges_from(&result, caller)
    );
}
