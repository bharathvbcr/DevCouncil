//! A build resolves what the extractor just produced, or what an earlier build
//! stored. The stored copy (`Extraction::for_durable_store`) holds less, so a
//! resolver rule that reads a dropped field gives a different graph the second
//! time. These tests resolve both copies and compare them.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{Resolution, ResolutionResult};
use devmap_resolve::Resolver;

/// Index and resolve `extractions` with a resolver of their own. Sharing one
/// would hide a difference made at the index stage.
fn resolve(extractions: &[Extraction]) -> ResolutionResult {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    resolver.resolve_all(extractions).unwrap()
}

/// Every edge and unresolved row, written out.
fn rows(result: &ResolutionResult) -> Vec<String> {
    let edges = result
        .edges
        .iter()
        .map(|e| serde_json::to_string(e).unwrap());
    let unresolved = result
        .unresolved
        .iter()
        .map(|u| serde_json::to_string(u).unwrap());
    edges.chain(unresolved).collect()
}

/// Resolve `files` as extracted and as stored, require one graph and one
/// ledger, and return them.
fn resolve_both(files: &[(&str, &str)]) -> ResolutionResult {
    let fresh: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let stored: Vec<Extraction> = fresh.iter().map(|ext| ext.for_durable_store()).collect();
    let (fresh, stored) = (resolve(&fresh), resolve(&stored));
    let (fresh_rows, stored_rows) = (rows(&fresh), rows(&stored));
    let only_in = |here: &[String], there: &[String]| {
        here.iter()
            .filter(|row| !there.contains(row))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(
        (
            only_in(&fresh_rows, &stored_rows),
            only_in(&stored_rows, &fresh_rows)
        ),
        (Vec::new(), Vec::new()),
        "rows only the fresh copy gives, then rows only the stored copy gives"
    );
    assert_eq!(fresh_rows, stored_rows);
    stored
}

/// The files `source_symbol` calls something in, with whether the binding came
/// from the namespace the call is written in.
fn callees(result: &ResolutionResult, source_symbol: &str) -> Vec<(String, bool)> {
    result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_symbol == source_symbol)
        .map(|e| {
            (
                e.target_symbol.clone(),
                matches!(
                    e.resolution.as_deref(),
                    Some(Resolution::SamePackage { .. })
                ),
            )
        })
        .collect()
}

/// Two namespaces declare `Store`. `new Store()` names the one in the caller's
/// namespace, and that is only readable while the call is known to construct.
#[test]
fn a_csharp_constructor_call_binds_the_type_of_its_own_namespace() {
    let result = resolve_both(&[
        (
            "Demo/Store.cs",
            "namespace Demo {\n  public class Store { public void Save() {} }\n}\n",
        ),
        (
            "Other/Store.cs",
            "namespace Other {\n  public class Store { public void Save() {} }\n}\n",
        ),
        (
            "Demo/App.cs",
            "namespace Demo {\n  public class App {\n    public void Run() { new Store().Save(); }\n    public void Far() { new Other.Store(); }\n  }\n}\n",
        ),
    ]);
    let run = callees(&result, "Demo/App.cs::App.Run");
    assert!(
        run.contains(&("Demo/Store.cs::Demo.Store".to_string(), true)),
        "{run:?}"
    );
    assert!(
        run.iter().all(|(target, _)| target.starts_with("Demo/")),
        "{run:?}"
    );
    let far = callees(&result, "Demo/App.cs::App.Far");
    assert_eq!(far.len(), 1, "{far:?}");
    assert_eq!(far[0].0, "Other/Store.cs::Other.Store");
}

/// The PHP form of the same question, for a bare and a qualified class name.
#[test]
fn a_php_constructor_call_binds_the_class_of_its_own_namespace() {
    let result = resolve_both(&[
        (
            "demo/Client.php",
            "<?php\nnamespace Demo;\nclass Client { public function go() {} }\n",
        ),
        (
            "other/Client.php",
            "<?php\nnamespace Other;\nclass Client { public function go() {} }\n",
        ),
        (
            "demo/App.php",
            "<?php\nnamespace Demo;\nclass App {\n  public function run() { (new Client())->go(); }\n  public function far() { new \\Other\\Client(); }\n}\n",
        ),
    ]);
    let run = callees(&result, "demo/App.php::App.run");
    assert!(
        run.contains(&("demo/Client.php::Client".to_string(), true)),
        "{run:?}"
    );
    assert!(
        run.iter().all(|(target, _)| target.starts_with("demo/")),
        "{run:?}"
    );
    let far = callees(&result, "demo/App.php::App.far");
    assert_eq!(far.len(), 1, "{far:?}");
    assert_eq!(far[0].0, "other/Client.php::Client");
}

/// Go packages with no `go.mod`: neither the canonical `// import` comment nor
/// a `package` line inside another comment survives storage, so neither may
/// decide where an import goes or which package a file is in.
#[test]
fn a_go_tree_without_a_module_file_resolves_alike() {
    let result = resolve_both(&[
        ("doc.go", "package zap // import \"go.uber.org/zap\"\n"),
        (
            "logger.go",
            "package zap\nimport \"go.uber.org/zap/zapcore\"\nfunc Run(c zapcore.Core) { zapcore.New(); c.Write() }\n",
        ),
        (
            "zapcore/core.go",
            "package zapcore\ntype Core interface { Write() }\nfunc New() {}\n",
        ),
        ("notes/a.go", "/*\npackage notes\n*/\nfunc A() {}\n"),
        ("notes/b.go", "package notes\nfunc B() { A() }\n"),
    ]);
    // Nothing stored says the import is this tree, so it stays external.
    assert_eq!(callees(&result, "logger.go::Run"), []);
    assert_eq!(
        callees(&result, "notes/b.go::B"),
        [("notes/a.go::A".to_string(), false)]
    );
}

/// The stored copy drops a call's `Call` reference unless its value is assigned,
/// so a decorator written `@many()` is only readable from `calls`. What it
/// returns is unknown, so `make`'s written return type says nothing about what
/// `make()` yields. `lru_cache()` returns the function's own value, and an
/// assigned call ahead of a `def` decorates nothing.
#[test]
fn a_python_decorator_call_hides_the_return_type_in_both_copies() {
    let result = resolve_both(&[(
        "m.py",
        "import functools\n\
         class A:\n    def run(self):\n        pass\n\n\
         def many():\n    def wrap(f):\n        return f\n    return wrap\n\n\
         @many()\ndef make() -> A:\n    return A()\n\n\
         @functools.lru_cache()\ndef cached() -> A:\n    return A()\n\n\
         settings = None\nsettings = many()\ndef plain() -> A:\n    return A()\n\n\
         def go():\n    make().run()\n\n\
         def go_cached():\n    cached().run()\n\n\
         def go_plain():\n    plain().run()\n",
    )]);
    let runs = |caller: &str| {
        callees(&result, caller)
            .iter()
            .any(|(target, _)| target == "m.py::A.run")
    };
    assert!(!runs("m.py::go"), "{:?}", callees(&result, "m.py::go"));
    assert!(runs("m.py::go_cached"));
    assert!(runs("m.py::go_plain"));
}

/// An argument spelled like the callee's path is no part of that path, so it is
/// reported when it resolves to nothing, also when only `calls` says where the
/// callee's name ends. A turbofish in the path changes nothing.
#[test]
fn a_rust_argument_spelled_like_the_callees_path_is_reported_in_both_copies() {
    let result = resolve_both(&[(
        "r.rs",
        "pub fn run() {\n    a::b::foo(a::b);\n    x::y::<u8>::z(x::y);\n}\n",
    )]);
    let reported = |receiver: &str, name: &str| {
        result
            .unresolved
            .iter()
            .filter(|row| row.receiver.as_deref() == Some(receiver) && row.callee_name == name)
            .count()
    };
    assert_eq!(reported("a", "b"), 1, "{:?}", result.unresolved);
    assert_eq!(reported("x", "y"), 1, "{:?}", result.unresolved);
}

/// The resolver and the analyzer never name `Extraction::source_code`.
///
/// Stored extractions hold no source text, so a rule that reads it gives one
/// answer when a file is extracted and another when it is reused. The tests
/// above see that only for the shapes they build; this one needs no fixture.
/// Test files (`*_tests.rs`) build extractions by hand and may name the field.
#[test]
fn no_resolver_or_analyzer_code_reads_source_text() {
    fn scan(dir: &std::path::Path, reads: &mut Vec<String>, scanned: &mut usize) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                scan(&path, reads, scanned);
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.ends_with(".rs") || name.ends_with("_tests.rs") {
                continue;
            }
            *scanned += 1;
            for (index, line) in std::fs::read_to_string(&path).unwrap().lines().enumerate() {
                let code = line.split("//").next().unwrap();
                if code.contains("source_code") {
                    reads.push(format!("{}:{}: {}", path.display(), index + 1, line.trim()));
                }
            }
        }
    }
    let resolve_crate = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for src in [
        resolve_crate.join("src"),
        resolve_crate.join("../devmap-analyze/src"),
    ] {
        let (mut reads, mut scanned) = (Vec::new(), 0);
        scan(&src, &mut reads, &mut scanned);
        assert!(scanned > 10, "{} holds the crate's code", src.display());
        assert!(
            reads.is_empty(),
            "stored extractions hold no source text; extract the fact into a field instead:\n{}",
            reads.join("\n")
        );
    }
}
