#[test]
fn evidence_size_keeps_an_escape_bound_for_hostile_names() {
    assert_eq!(super::escaped_evidence_bytes("defs/ordinary.rs"), 16);
    for value in (0u8..=127)
        .map(|byte| char::from(byte).to_string())
        .chain(["é", "\u{85}", "\u{200d}", "\u{2028}", "😀"].map(str::to_owned))
    {
        let debug_bytes = format!("{value:?}").len() - 2;
        assert!(super::escaped_evidence_bytes(&value) >= debug_bytes as u64);
    }
    assert_eq!(super::escaped_evidence_bytes("\"\\\n\0"), 24);
}

#[test]
fn parent_dir_splits_on_either_separator() {
    use super::Resolver;
    assert_eq!(Resolver::parent_dir("a/b.go"), "a");
    assert_eq!(Resolver::parent_dir("a\\b.go"), "a");
    assert_eq!(Resolver::parent_dir("a\\b\\c.go"), "a/b");
    assert_eq!(Resolver::parent_dir("a/b\\c.go"), "a/b");
    assert_eq!(Resolver::parent_dir("b.go"), ".");
    assert_eq!(Resolver::parent_dir("\\b.go"), "/");
}

#[cfg(feature = "parse")]
use super::*;
#[cfg(feature = "parse")]
use devmap_extract::extract_file;

#[test]
#[cfg(feature = "parse")]
fn relative_js_import_uses_parent_dir_not_filename() {
    let a = extract_file("pkg/a.js", "import './b'\nexport function fromA() {}\n");
    let b = extract_file("pkg/b.js", "export function fromB() {}\n");
    let mut resolver = Resolver::new();
    resolver.index_extractions(&[a.clone(), b.clone()]);
    let result = resolver.resolve_all(&[a, b]).unwrap();
    assert!(
        result.edges.iter().any(|e| {
            e.edge_kind == EdgeKind::Imports
                && e.source_file == "pkg/a.js"
                && e.target_file == "pkg/b.js"
        }),
        "expected import edge pkg/a.js -> pkg/b.js, got {:?}",
        result.edges
    );
}

#[cfg(feature = "parse")]
fn resolve_one(path: &str, source: &str) -> (devmap_extract::model::Extraction, ResolutionResult) {
    let extraction = extract_file(path, source);
    let mut resolver = Resolver::new();
    resolver.index_extractions(std::slice::from_ref(&extraction));
    let result = resolver
        .resolve_all(std::slice::from_ref(&extraction))
        .expect("resolution budget");
    (extraction, result)
}

#[cfg(feature = "parse")]
fn call_targets(result: &ResolutionResult, source_suffix: &str) -> Vec<(String, String)> {
    result
        .edges
        .iter()
        .filter(|edge| {
            edge.edge_kind == EdgeKind::Calls && edge.source_symbol.ends_with(source_suffix)
        })
        .filter_map(|edge| {
            let kind = edge.resolution.as_ref()?.kind().label().to_string();
            Some((edge.target_symbol.clone(), kind))
        })
        .collect()
}

/// `self::helper()` inside an impl is the module path. `self.helper()` is the
/// method. Both names exist, so binding the path as ReceiverType is the bug.
#[test]
#[cfg(feature = "parse")]
fn self_path_inside_an_impl_binds_the_free_function() {
    let source = "\
fn helper() {}\n\
struct S;\n\
impl S {\n\
    fn helper(&self) {}\n\
    fn run(&self) {\n\
        self::helper();\n\
        self.helper();\n\
        let named = self::helper;\n\
    }\n\
}\n\
fn outside() { self::helper(); }\n\
";
    let (extraction, result) = resolve_one("src/s.rs", source);
    let path_receivers: Vec<_> = extraction
        .calls
        .iter()
        .filter(|call| call.callee_name == "helper")
        .map(|call| call.receiver_expr.as_deref())
        .collect();
    assert!(
        path_receivers.contains(&Some("self::")),
        "the path call must not be stored as the value self; got {path_receivers:?}"
    );
    assert!(
        path_receivers.contains(&Some("self")),
        "the field call must stay the value self; got {path_receivers:?}"
    );

    let from_run = call_targets(&result, "::S.run");
    assert!(
        from_run
            .iter()
            .any(|(target, kind)| { target == "src/s.rs::helper" && kind == "SameFile" }),
        "self::helper() must name the free function; got {from_run:?}"
    );
    assert!(
        from_run
            .iter()
            .any(|(target, kind)| { target == "src/s.rs::S.helper" && kind == "ReceiverType" }),
        "self.helper() must stay the method; got {from_run:?}"
    );
    assert!(
        !from_run.iter().any(|(target, kind)| {
            target == "src/s.rs::S.helper" && kind != "ReceiverType"
                || target == "src/s.rs::helper" && kind == "ReceiverType"
        }),
        "the path must not be a ReceiverType edge onto the method; got {from_run:?}"
    );

    let named = result.edges.iter().any(|edge| {
        edge.edge_kind == EdgeKind::References
            && edge.source_symbol.ends_with("::S.run")
            && edge.target_symbol == "src/s.rs::helper"
            && edge
                .resolution
                .as_ref()
                .is_some_and(|resolution| resolution.kind().label() == "SameFile")
    });
    assert!(
        named,
        "a self::helper value must reference the free function; got {:?}",
        result
            .edges
            .iter()
            .filter(|edge| edge.edge_kind == EdgeKind::References)
            .map(|edge| format!("{} -> {}", edge.source_symbol, edge.target_symbol))
            .collect::<Vec<_>>()
    );

    let from_outside = call_targets(&result, "::outside");
    assert!(
        from_outside
            .iter()
            .any(|(target, kind)| { target == "src/s.rs::helper" && kind == "SameFile" }),
        "self::helper() outside an impl must keep naming the free function; got {from_outside:?}"
    );
}

/// No method of the same name. The old value-self guard skipped the path and
/// left the free function with no caller.
#[test]
#[cfg(feature = "parse")]
fn self_path_inside_an_impl_binds_the_free_function_when_no_method_exists() {
    let source = "\
fn helper() {}\n\
struct S;\n\
impl S {\n\
    fn run(&self) { self::helper(); }\n\
}\n\
";
    let (_, result) = resolve_one("src/s.rs", source);
    let from_run = call_targets(&result, "::S.run");
    assert!(
        from_run
            .iter()
            .any(|(target, kind)| { target == "src/s.rs::helper" && kind == "SameFile" }),
        "a path with no method homonym must still name the free function; got {from_run:?}"
    );
}

/// A method and no free function. The path must not invent a ReceiverType edge.
#[test]
#[cfg(feature = "parse")]
fn self_path_does_not_bind_a_method_when_the_module_has_no_function() {
    let source = "\
struct S;\n\
impl S {\n\
    fn helper(&self) {}\n\
    fn run(&self) { self::helper(); }\n\
}\n\
";
    let (_, result) = resolve_one("src/s.rs", source);
    let from_run = call_targets(&result, "::S.run");
    assert!(
        from_run
            .iter()
            .all(|(target, kind)| { !(target.ends_with("helper") && kind == "ReceiverType") }),
        "self::helper() is not the method; got {from_run:?}"
    );
}

/// The same four facts on a non-ascii path and a non-ascii free function, and
/// on a trait impl, which is still inside a type.
#[test]
#[cfg(feature = "parse")]
fn self_path_on_a_unicode_file_and_a_trait_impl_stays_the_free_function() {
    let source = "\
fn 帮助() {}\n\
fn helper() {}\n\
trait T { fn run(&self); }\n\
struct S;\n\
impl T for S {\n\
    fn run(&self) {\n\
        self::帮助();\n\
        self::helper();\n\
        let named = self::helper;\n\
        let named_unicode = self::帮助;\n\
    }\n\
}\n\
";
    let (extraction, result) = resolve_one("src/配置.rs", source);
    assert!(
        extraction.references.iter().any(|reference| {
            reference.kind == ReferenceKind::Name
                && reference.name == "帮助"
                && reference.receiver_expr.as_deref() == Some("self::")
        }),
        "self::帮助 must emit a Name reference; references: {:?}",
        extraction
            .references
            .iter()
            .map(|r| (&r.name, r.kind, r.receiver_expr.as_deref()))
            .collect::<Vec<_>>()
    );
    assert!(
        extraction.calls.iter().any(|call| {
            call.callee_name == "帮助" && call.receiver_expr.as_deref() == Some("self::")
        }),
        "unicode path call must keep the module spelling; calls: {:?}",
        extraction
            .calls
            .iter()
            .map(|call| (call.callee_name.as_str(), call.receiver_expr.as_deref()))
            .collect::<Vec<_>>()
    );
    let from_run = call_targets(&result, "::S.run");
    assert!(
        from_run
            .iter()
            .any(|(target, kind)| { target == "src/配置.rs::帮助" && kind == "SameFile" }),
        "trait-impl self:: path must name the free function; got {from_run:?}"
    );
    assert!(
        result.edges.iter().any(|edge| {
            edge.edge_kind == EdgeKind::References
                && edge.target_symbol == "src/配置.rs::帮助"
                && edge
                    .resolution
                    .as_ref()
                    .is_some_and(|resolution| resolution.kind().label() == "SameFile")
        }),
        "a self::帮助 value in a unicode path must name the free function; edges {:?}",
        result
            .edges
            .iter()
            .filter(|edge| edge.edge_kind == EdgeKind::References)
            .map(|edge| format!("{} -> {}", edge.source_symbol, edge.target_symbol))
            .collect::<Vec<_>>()
    );
    assert!(
        result.edges.iter().any(|edge| {
            edge.edge_kind == EdgeKind::References
                && edge.target_symbol == "src/配置.rs::helper"
                && edge
                    .resolution
                    .as_ref()
                    .is_some_and(|resolution| resolution.kind().label() == "SameFile")
        }),
        "a self::helper value in a unicode path must name the free function; edges {:?}",
        result
            .edges
            .iter()
            .filter(|edge| edge.edge_kind == EdgeKind::References)
            .map(|edge| format!("{} -> {}", edge.source_symbol, edge.target_symbol))
            .collect::<Vec<_>>()
    );
}

/// `self::helper()` written in an inline module is still a path. The module
/// is flattened into the file, and the only `helper` here is a method, so the
/// path must stay unresolved rather than becoming that method.
#[test]
#[cfg(feature = "parse")]
fn self_path_inside_an_inline_module_does_not_bind_a_method() {
    let source = "\
struct S;\n\
impl S {\n\
    fn helper(&self) {}\n\
}\n\
mod child {\n\
    fn run() { self::helper(); }\n\
}\n\
";
    let (extraction, result) = resolve_one("src/s.rs", source);
    assert!(
        extraction.calls.iter().any(|call| {
            call.callee_name == "helper" && call.receiver_expr.as_deref() == Some("self::")
        }),
        "inline-module path must keep the module spelling; calls {:?}",
        extraction
            .calls
            .iter()
            .map(|call| (call.callee_name.as_str(), call.receiver_expr.as_deref()))
            .collect::<Vec<_>>()
    );
    let bound: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Calls && edge.target_symbol.ends_with("helper"))
        .map(|edge| {
            format!(
                "{} -> {} {}",
                edge.source_symbol,
                edge.target_symbol,
                edge.resolution
                    .as_ref()
                    .map(|resolution| resolution.kind().label())
                    .unwrap_or("none")
            )
        })
        .collect();
    assert!(
        bound.is_empty(),
        "self::helper() in a module is not the method; got {bound:?}"
    );
}

/// `super::helper()` inside a method that is itself inside `mod tests` is
/// absorbed to this file's module. That must name the free function, not the
/// method of the same name on the enclosing type.
#[test]
#[cfg(feature = "parse")]
fn absorbed_super_inside_a_nested_method_binds_the_free_function() {
    let source = "\
fn helper() {}\n\
struct S;\n\
impl S { fn helper(&self) {} }\n\
mod tests {\n\
    impl S {\n\
        fn run(&self) { super::helper(); }\n\
    }\n\
}\n\
";
    let (extraction, result) = resolve_one("src/s.rs", source);
    assert!(
        extraction.calls.iter().any(|call| {
            call.callee_name == "helper" && call.receiver_expr.as_deref() == Some("self::")
        }),
        "absorbed super must be the module spelling; calls {:?}",
        extraction
            .calls
            .iter()
            .map(|call| (call.callee_name.as_str(), call.receiver_expr.as_deref()))
            .collect::<Vec<_>>()
    );
    let from_run = call_targets(&result, "::S.run");
    assert!(
        from_run
            .iter()
            .any(|(target, kind)| { target == "src/s.rs::helper" && kind == "SameFile" }),
        "super::helper() inside the nested method must name the free function; got {from_run:?}"
    );
    assert!(
        from_run
            .iter()
            .all(|(target, kind)| { !(target.ends_with("S.helper") && kind == "ReceiverType") }),
        "super::helper() must not bind the method; got {from_run:?}"
    );
}

#[cfg(feature = "parse")]
fn resolve_files(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver
        .resolve_all(&extractions)
        .expect("resolution budget")
}

#[test]
#[cfg(feature = "parse")]
fn rust_receiver_rejects_cross_crate_private_method_and_private_type() {
    let result = resolve_files(&[
        (
            "crate_a/src/lib.rs",
            "\
pub struct Service;\n\
impl Service {\n\
    fn secret(&self) {}\n\
}\n\
struct PrivateBox;\n\
impl PrivateBox {\n\
    pub fn open(&self) {}\n\
}\n\
",
        ),
        (
            "crate_b/src/lib.rs",
            "\
pub fn caller(svc: &Service, bx: &PrivateBox) {\n\
    svc.secret();\n\
    bx.open();\n\
}\n\
",
        ),
    ]);
    let from_caller = call_targets(&result, "::caller");
    assert!(
        from_caller.is_empty(),
        "cross-crate private method or private type must not bind; got {from_caller:?}"
    );
}

#[test]
#[cfg(feature = "parse")]
fn rust_receiver_rejects_std_process_command_against_public_namesake() {
    let result = resolve_files(&[
        (
            "crate_a/src/lib.rs",
            "\
pub struct Command;\n\
impl Command {\n\
    pub fn new(_: &str) -> Self { Command }\n\
    pub fn arg(&mut self, _: &str) -> &mut Self { self }\n\
}\n\
",
        ),
        (
            "crate_b/src/lib.rs",
            "\
pub fn qualified_param(cmd: &mut std::process::Command) {\n\
    cmd.arg(\"-la\");\n\
}\n\
pub fn qualified_ctor() {\n\
    let mut cmd = std::process::Command::new(\"ls\");\n\
    cmd.arg(\"-la\");\n\
}\n\
",
        ),
        (
            "crate_c/src/lib.rs",
            "\
use std::process::Command;\n\
pub fn imported_param(cmd: &mut Command) {\n\
    cmd.arg(\"-la\");\n\
}\n\
pub fn imported_ctor() {\n\
    let mut cmd = Command::new(\"ls\");\n\
    cmd.arg(\"-la\");\n\
}\n\
",
        ),
    ]);
    for caller in [
        "::qualified_param",
        "::qualified_ctor",
        "::imported_param",
        "::imported_ctor",
    ] {
        let targets = call_targets(&result, caller);
        assert!(
            targets
                .iter()
                .all(|(target, _)| !target.ends_with("Command.arg")),
            "std::process::Command in {caller} must not bind to in-repo Command.arg; got {targets:?}"
        );
    }
}

#[test]
#[cfg(feature = "parse")]
fn rust_receiver_allows_same_crate_pub_crate_method_call() {
    let result = resolve_files(&[
        ("crate_a/src/lib.rs", "mod inner;\nmod caller;\n"),
        (
            "crate_a/src/inner.rs",
            "\
pub(crate) struct Worker;\n\
impl Worker {\n\
    pub(crate) fn run(&self) {}\n\
}\n\
",
        ),
        (
            "crate_a/src/caller.rs",
            "\
use crate::inner::Worker;\n\
pub(crate) fn invoke(w: &Worker) {\n\
    w.run();\n\
}\n\
",
        ),
    ]);
    let from_invoke = call_targets(&result, "::invoke");
    assert!(
        from_invoke.iter().any(|(target, kind)| {
            target == "crate_a/src/inner.rs::Worker.run" && kind == "ReceiverType"
        }),
        "same-crate pub(crate) method call must bind as ReceiverType; got {from_invoke:?}"
    );
}

#[test]
#[cfg(feature = "parse")]
fn rust_receiver_allows_valid_cross_crate_pub_method_call() {
    let result = resolve_files(&[
        (
            "crate_a/src/lib.rs",
            "\
pub struct Client;\n\
impl Client {\n\
    pub fn send(&self) {}\n\
}\n\
",
        ),
        (
            "crate_b/src/lib.rs",
            "\
pub fn dispatch(c: &Client) {\n\
    c.send();\n\
}\n\
",
        ),
    ]);
    let from_dispatch = call_targets(&result, "::dispatch");
    assert!(
        from_dispatch.iter().any(|(target, kind)| {
            target == "crate_a/src/lib.rs::Client.send" && kind == "ReceiverType"
        }),
        "valid cross-crate pub method call must bind as ReceiverType; got {from_dispatch:?}"
    );
}

#[test]
#[cfg(feature = "parse")]
fn rust_receiver_resolves_cfg_duplicate_method_identities_in_same_file() {
    let result = resolve_files(&[
        (
            "crate_a/src/lib.rs",
            "\
pub struct Runner;\n\
impl Runner {\n\
    #[cfg(unix)]\n\
    pub fn run(&self) {}\n\
    #[cfg(windows)]\n\
    pub fn run(&self) {}\n\
}\n\
",
        ),
        (
            "crate_b/src/lib.rs",
            "\
pub fn invoke(r: &Runner) {\n\
    r.run();\n\
}\n\
",
        ),
    ]);
    let from_invoke = call_targets(&result, "::invoke");
    assert!(
        from_invoke.iter().any(|(target, kind)| {
            target == "crate_a/src/lib.rs::Runner.run" && kind == "ReceiverType"
        }),
        "cfg-duplicated visible method in same file must bind to canonical identity; got {from_invoke:?}"
    );
}

#[test]
#[cfg(feature = "parse")]
fn rust_receiver_allows_cross_crate_pub_trait_and_trait_impl_methods() {
    let result = resolve_files(&[
        (
            "crate_a/src/lib.rs",
            "\
pub trait Speak {\n\
    fn speak(&self);\n\
}\n\
pub struct Dog;\n\
impl Speak for Dog {\n\
    fn speak(&self) {}\n\
}\n\
trait HiddenTrait {\n\
    fn whisper(&self);\n\
}\n\
struct HiddenDog;\n\
impl Speak for HiddenDog {\n\
    fn speak(&self) {}\n\
}\n\
",
        ),
        (
            "crate_b/src/lib.rs",
            "\
pub fn call_dyn(s: &dyn Speak) {\n\
    s.speak();\n\
}\n\
pub fn call_dog(d: &Dog) {\n\
    d.speak();\n\
}\n\
pub fn call_hidden_trait(h: &dyn HiddenTrait) {\n\
    h.whisper();\n\
}\n\
pub fn call_hidden_dog(h: &HiddenDog) {\n\
    h.speak();\n\
}\n\
",
        ),
    ]);
    let from_dyn = call_targets(&result, "::call_dyn");
    assert!(
        from_dyn.iter().any(|(target, kind)| {
            target == "crate_a/src/lib.rs::Speak.speak" && kind == "ReceiverType"
        }),
        "cross-crate pub trait method must bind as ReceiverType; got {from_dyn:?}"
    );
    let from_dog = call_targets(&result, "::call_dog");
    assert!(
        from_dog.iter().any(|(target, kind)| {
            target == "crate_a/src/lib.rs::Dog.speak" && kind == "ReceiverType"
        }),
        "cross-crate trait-impl method on pub struct must bind as ReceiverType; got {from_dog:?}"
    );
    let from_hidden_trait = call_targets(&result, "::call_hidden_trait");
    assert!(
        from_hidden_trait
            .iter()
            .all(|(target, _)| target != "crate_a/src/lib.rs::HiddenTrait.whisper"),
        "cross-crate private trait method must not bind; got {from_hidden_trait:?}"
    );
    let from_hidden_dog = call_targets(&result, "::call_hidden_dog");
    assert!(
        from_hidden_dog
            .iter()
            .all(|(target, _)| target != "crate_a/src/lib.rs::HiddenDog.speak"),
        "cross-crate trait-impl method on private struct must not bind; got {from_hidden_dog:?}"
    );
}

#[test]
#[cfg(feature = "parse")]
fn go_split_file_receiver_method_resolves_parent_to_declaring_type() {
    let file_go = extract_file(
        "backend/go_orchestrator/policy/file.go",
        "package policy\n\ntype FileGate struct{}\n\nfunc (g *FileGate) Check() bool { return true }\n",
    );
    let host_path_go = extract_file(
        "backend/go_orchestrator/policy/host_path.go",
        "package policy\n\nfunc (g *FileGate) EvaluateHostPath() bool { return g.Check() }\n",
    );
    let extractions = vec![file_go, host_path_go];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let result = resolver
        .resolve_all(&extractions)
        .expect("resolution budget");

    let contains: Vec<_> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Contains)
        .collect();

    assert!(
        !contains
            .iter()
            .any(|e| e.source_symbol == "backend/go_orchestrator/policy/host_path.go::FileGate"),
        "must not emit phantom Contains parent host_path.go::FileGate; got {contains:?}"
    );
    assert!(
        contains.iter().any(|e| {
            e.source_file == "backend/go_orchestrator/policy/file.go"
                && e.source_symbol == "backend/go_orchestrator/policy/file.go::FileGate"
                && e.target_file == "backend/go_orchestrator/policy/host_path.go"
                && e.target_symbol.ends_with("EvaluateHostPath")
                && matches!(
                    e.resolution.as_deref(),
                    Some(Resolution::SamePackage { .. })
                )
        }),
        "expected cross-file SamePackage Contains from file.go::FileGate to EvaluateHostPath; got {contains:?}"
    );
    assert!(
        contains.iter().any(|e| {
            e.source_file == "backend/go_orchestrator/policy/host_path.go"
                && e.source_symbol == "backend/go_orchestrator/policy/host_path.go"
                && e.target_symbol.ends_with("EvaluateHostPath")
                && matches!(e.resolution.as_deref(), Some(Resolution::SameFile { .. }))
        }),
        "expected file Contains edge from host_path.go to EvaluateHostPath; got {contains:?}"
    );
    assert!(
        contains.iter().any(|e| {
            e.source_file == "backend/go_orchestrator/policy/file.go"
                && e.source_symbol == "backend/go_orchestrator/policy/file.go::FileGate"
                && e.target_symbol.ends_with("Check")
                && matches!(e.resolution.as_deref(), Some(Resolution::SameFile { .. }))
        }),
        "same-file method must preserve SameFile Contains edge; got {contains:?}"
    );
    assert!(
        resolver.dangling_contains_sources(&result).is_empty(),
        "expected no dangling Contains sources, got {:?}",
        resolver.dangling_contains_sources(&result)
    );
}

#[test]
#[cfg(feature = "parse")]
fn rust_split_file_impl_resolves_parent_to_declaring_type() {
    let lib_rs = extract_file(
        "src/lib.rs",
        "mod imported;\nmod crate_path;\npub struct Engine;\n",
    );
    let imported_rs = extract_file(
        "src/imported.rs",
        "use super::Engine;\nimpl Engine {\n    pub fn run(&self) {}\n}\n",
    );
    let crate_path_rs = extract_file(
        "src/crate_path.rs",
        "impl crate::Engine {\n    pub fn stop(&self) {}\n}\n",
    );
    let extractions = vec![lib_rs, imported_rs, crate_path_rs];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let result = resolver
        .resolve_all(&extractions)
        .expect("resolution budget");

    let contains: Vec<_> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Contains)
        .collect();

    assert!(
        !contains.iter().any(|e| {
            e.source_symbol == "src/imported.rs::Engine"
                || e.source_symbol == "src/crate_path.rs::crate::Engine"
                || e.source_symbol == "src/crate_path.rs::Engine"
        }),
        "must not emit phantom Rust impl Contains parents; got {contains:?}"
    );
    assert!(
        contains.iter().any(|e| {
            e.source_file == "src/lib.rs"
                && e.source_symbol == "src/lib.rs::Engine"
                && e.target_file == "src/imported.rs"
                && e.target_symbol.ends_with(".run")
                && matches!(
                    e.resolution.as_deref(),
                    Some(Resolution::ImportScoped { .. })
                )
        }),
        "expected ImportScoped Contains from src/lib.rs::Engine to imported.rs::Engine.run; got {contains:?}"
    );
    assert!(
        contains.iter().any(|e| {
            e.source_file == "src/lib.rs"
                && e.source_symbol == "src/lib.rs::Engine"
                && e.target_file == "src/crate_path.rs"
                && e.target_symbol.ends_with(".stop")
                && matches!(
                    e.resolution.as_deref(),
                    Some(Resolution::SamePackage { .. })
                )
        }),
        "expected SamePackage Contains from src/lib.rs::Engine to crate_path.rs::*.stop; got {contains:?}"
    );
    assert!(
        resolver.dangling_contains_sources(&result).is_empty(),
        "expected no dangling Contains sources, got {:?}",
        resolver.dangling_contains_sources(&result)
    );
}

#[test]
#[cfg(feature = "parse")]
fn rust_impl_on_external_type_omits_phantom_parent_contains() {
    let ext_rs = extract_file(
        "src/ext.rs",
        "impl ExternalWidget {\n    pub fn render(&self) {}\n}\n",
    );
    let extractions = vec![ext_rs];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let result = resolver
        .resolve_all(&extractions)
        .expect("resolution budget");

    let contains: Vec<_> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Contains)
        .collect();

    assert!(
        !contains
            .iter()
            .any(|e| e.source_symbol == "src/ext.rs::ExternalWidget"),
        "must omit phantom type Contains edge for unindexed external type; got {contains:?}"
    );
    assert!(
        contains.iter().any(|e| {
            e.source_file == "src/ext.rs"
                && e.source_symbol == "src/ext.rs"
                && e.target_symbol.ends_with(".render")
        }),
        "must keep file Contains edge for external-type impl method; got {contains:?}"
    );
    assert!(
        resolver.dangling_contains_sources(&result).is_empty(),
        "expected no dangling Contains sources, got {:?}",
        resolver.dangling_contains_sources(&result)
    );
}

#[test]
#[cfg(feature = "parse")]
fn go_split_file_contains_updates_on_delta_type_move_and_removal() {
    let file_go = extract_file(
        "policy/file.go",
        "package policy\n\ntype FileGate struct{}\n",
    );
    let host_path_go = extract_file(
        "policy/host_path.go",
        "package policy\n\nfunc (g *FileGate) EvaluateHostPath() bool { return true }\n",
    );
    let initial = vec![file_go.clone(), host_path_go.clone()];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&initial);
    let reuse = resolver
        .resolve_all_with_limits_reusing(&initial, ResolutionLimits::default(), BTreeMap::new())
        .expect("initial resolve");
    assert!(
        resolver.dangling_contains_sources(&reuse.result).is_empty(),
        "initial resolve must have no dangling Contains sources"
    );

    let mut state = ResolutionStateSnapshot::from_full_resolve(
        &initial,
        reuse.result.edges,
        reuse.result.unresolved,
        reuse.file_index_deps,
        reuse.budget,
    );

    // Move `FileGate` from `policy/file.go` to `policy/types.go` via delta update.
    let file_go_empty = extract_file("policy/file.go", "package policy\n\nfunc helper() {}\n");
    let types_go = extract_file(
        "policy/types.go",
        "package policy\n\ntype FileGate struct{}\n",
    );
    let changed = vec![file_go_empty.clone(), types_go.clone()];
    let outcome = resolver.update_extractions_delta(&changed, &[], &[]);
    if let DeltaIndexOutcome::Applied {
        mutated_buckets, ..
    } = outcome
    {
        let changed_paths: BTreeSet<String> = changed.iter().map(|e| e.file_path.clone()).collect();
        let invalidated = state.invalidated_files(&mutated_buckets, &changed_paths);
        assert!(
            invalidated.iter().any(|p| p == "policy/host_path.go"),
            "moving FileGate must invalidate policy/host_path.go; got {invalidated:?}"
        );
        resolver
            .resolve_delta_with_limits(
                &changed,
                std::slice::from_ref(&host_path_go),
                &[],
                &mut state,
                ResolutionLimits::default(),
            )
            .expect("delta resolve after type move");
    } else {
        // Fallback to full re-index is also valid when Go global surface changes.
        let moved = vec![
            file_go_empty.clone(),
            types_go.clone(),
            host_path_go.clone(),
        ];
        resolver.index_extractions(&moved);
        let reuse2 = resolver
            .resolve_all_with_limits_reusing(&moved, ResolutionLimits::default(), BTreeMap::new())
            .expect("full resolve after move");
        state = ResolutionStateSnapshot::from_full_resolve(
            &moved,
            reuse2.result.edges,
            reuse2.result.unresolved,
            reuse2.file_index_deps,
            reuse2.budget,
        );
    }

    assert!(
        resolver
            .dangling_contains_sources_in_edges(&state.edges)
            .is_empty(),
        "no dangling Contains sources after move: {:?}",
        resolver.dangling_contains_sources_in_edges(&state.edges)
    );
    assert!(
        state.edges.iter().any(|e| {
            e.edge_kind == EdgeKind::Contains
                && e.source_file == "policy/types.go"
                && e.source_symbol == "policy/types.go::FileGate"
                && e.target_file == "policy/host_path.go"
                && e.target_symbol.ends_with("EvaluateHostPath")
        }),
        "expected Contains edge updated to policy/types.go::FileGate; got {:?}",
        state
            .edges
            .iter()
            .filter(|e| e.edge_kind == EdgeKind::Contains)
            .collect::<Vec<_>>()
    );
    assert!(
        !state
            .edges
            .iter()
            .any(|e| e.edge_kind == EdgeKind::Contains
                && e.source_symbol == "policy/file.go::FileGate"),
        "stale Contains edge from policy/file.go::FileGate must be removed"
    );

    // Editing `policy/types.go` with a comment must NOT drop the cross-file Contains edge
    // owned by `policy/host_path.go` when `policy/host_path.go` is not invalidated.
    let types_go_comment = extract_file(
        "policy/types.go",
        "package policy\n\n// comment\ntype FileGate struct{}\n",
    );
    if let DeltaIndexOutcome::Applied {
        mutated_buckets, ..
    } = resolver.update_extractions_delta(std::slice::from_ref(&types_go_comment), &[], &[])
    {
        let changed_paths: BTreeSet<String> = ["policy/types.go".to_string()].into_iter().collect();
        let invalidated = state.invalidated_files(&mutated_buckets, &changed_paths);
        let inv_exts: Vec<Extraction> = invalidated
            .iter()
            .filter(|p| p.as_str() == "policy/host_path.go")
            .map(|_| host_path_go.clone())
            .collect();
        resolver
            .resolve_delta_with_limits(
                std::slice::from_ref(&types_go_comment),
                &inv_exts,
                &[],
                &mut state,
                ResolutionLimits::default(),
            )
            .expect("delta resolve after comment edit");
        assert!(
            state.edges.iter().any(|e| {
                e.edge_kind == EdgeKind::Contains
                    && e.source_file == "policy/types.go"
                    && e.source_symbol == "policy/types.go::FileGate"
                    && e.target_file == "policy/host_path.go"
                    && e.target_symbol.ends_with("EvaluateHostPath")
            }),
            "comment-only edit to declaring file must retain cross-file Contains edge"
        );
    }
}
