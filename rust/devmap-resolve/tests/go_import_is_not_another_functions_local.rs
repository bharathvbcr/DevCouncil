//! A Go file may import a package and, in another function, call a local by the
//! same name. The local hides the import only where it is in scope, so its type
//! must not reach a call on the package.

use devmap_extract::extract_file;
use devmap_resolve::Resolver;

const SOURCE: &str = "package svc\n\nimport \"log\"\n\n\
    type Logger struct{}\n\nfunc (l *Logger) Print(s string) {}\n\n\
    func Param(log *Logger) {\n\tlog.Print(\"a\")\n}\n\n\
    func Local() {\n\tlog := &Logger{}\n\tlog.Print(\"b\")\n}\n\n\
    func Real() {\n\tlog.Print(\"c\")\n}\n";

fn callers_bound_to_print(source: &str) -> Vec<String> {
    let extractions = vec![extract_file("svc/svc.go", source)];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver
        .resolve_all(&extractions)
        .unwrap()
        .edges
        .into_iter()
        .filter(|edge| edge.target_file == "svc/svc.go" && edge.target_symbol.ends_with("Print"))
        .map(|edge| edge.source_symbol)
        .collect()
}

#[test]
fn a_call_on_an_import_is_not_typed_by_another_functions_local() {
    let bound = callers_bound_to_print(SOURCE);
    let binds = |caller: &str| bound.iter().any(|symbol| symbol.ends_with(caller));
    assert!(binds("Param"), "a parameter hides the import: {bound:?}");
    assert!(binds("Local"), "a local hides the import: {bound:?}");
    assert!(!binds("Real"), "log.Print is the package's: {bound:?}");
}

/// A dot import turns the type evaluator off for the file, so the receiver's
/// type comes from the bindings alone. There too the import is told apart from
/// the locals that hide it, and from a receiver that is no import at all.
#[test]
fn only_the_import_loses_its_type_where_the_evaluator_abstains() {
    let source = SOURCE.replace("import \"log\"", "import (\n\t. \"fmt\"\n\t\"log\"\n)")
        + "\nfunc Plain(out *Logger) {\n\tout.Print(\"d\")\n}\n";
    let bound = callers_bound_to_print(&source);
    let binds = |caller: &str| bound.iter().any(|symbol| symbol.ends_with(caller));
    for caller in ["Param", "Local", "Plain"] {
        assert!(binds(caller), "{caller} calls Logger.Print: {bound:?}");
    }
    assert!(!binds("Real"), "log.Print is the package's: {bound:?}");
}
