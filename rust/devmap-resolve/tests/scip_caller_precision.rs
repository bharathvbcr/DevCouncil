//! SCIP caller precision regression tests covering direct and interface strata
//! across Python, Go, Rust, and TypeScript.
//!
//! Ensures receiver, import, and local-scope filtering prevent false-positive
//! namesake edges while preserving true direct and interface callers.

use devmap_extract::extract_file;
use devmap_extract::model::EdgeKind;
use devmap_resolve::Resolver;

fn resolve_files(files: &[(&str, &str)]) -> devmap_resolve::ResolutionResult {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver
        .resolve_all(&extractions)
        .expect("resolve fixture corpus")
}

fn callers_of<'a>(
    res: &'a devmap_resolve::ResolutionResult,
    target_suffix: &str,
) -> Vec<(&'a str, &'a str)> {
    let mut out: Vec<(&'a str, &'a str)> = res
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls && e.target_symbol.ends_with(target_suffix))
        .map(|e| (e.source_file.as_str(), e.source_symbol.as_str()))
        .collect();
    out.sort();
    out.dedup();
    out
}

#[test]
fn python_direct_and_interface_caller_precision() {
    let res = resolve_files(&[
        ("helper.py", "def compute(x):\n    return x + 1\n"),
        (
            "caller.py",
            "from helper import compute\n\ndef run():\n    return compute(41)\n",
        ),
        (
            "noise.py",
            "def unrelated(obj):\n    compute = lambda v: v\n    return compute(1) + obj.compute(2)\n",
        ),
        (
            "iface.py",
            "class Formatter:\n    def format(self, text):\n        return text\n\nclass JsonFormatter(Formatter):\n    def format(self, text):\n        return text\n",
        ),
        (
            "other_cls.py",
            "class Other:\n    def format(self, text):\n        return text\n",
        ),
        (
            "use_iface.py",
            "from iface import Formatter\n\ndef render(fmt: Formatter):\n    return fmt.format('hi')\n",
        ),
    ]);

    let compute_callers = callers_of(&res, "helper.py::compute");
    assert_eq!(
        compute_callers,
        vec![("caller.py", "caller.py::run")],
        "shadowed local and untyped receiver in noise.py must not falsely bind to helper.py::compute"
    );

    let other_format_callers = callers_of(&res, "other_cls.py::Other.format");
    assert!(
        other_format_callers.is_empty(),
        "typed Formatter.format call must not falsely bind to unrelated Other.format: {other_format_callers:?}"
    );
}

#[test]
fn go_direct_and_interface_caller_precision() {
    let res = resolve_files(&[
        ("go.mod", "module example.com/app\n\ngo 1.22\n"),
        (
            "pkg/a/a.go",
            "package a\n\nfunc Load() int {\n\treturn 1\n}\n",
        ),
        (
            "pkg/b/b.go",
            "package b\n\nimport \"example.com/app/pkg/a\"\n\nfunc Run() int {\n\treturn a.Load()\n}\n",
        ),
        (
            "pkg/c/c.go",
            "package c\n\nfunc Load() int {\n\treturn 2\n}\n\nfunc Local() int {\n\treturn Load()\n}\n",
        ),
        (
            "pkg/store/store.go",
            "package store\n\ntype Store interface {\n\tSave() error\n\tClose() error\n}\n\ntype MemStore struct{}\n\nfunc (m *MemStore) Save() error {\n\treturn nil\n}\n\nfunc (m *MemStore) Close() error {\n\treturn nil\n}\n",
        ),
        (
            "pkg/noise/noise.go",
            "package noise\n\ntype Unrelated struct{}\n\nfunc (u *Unrelated) Save() error {\n\treturn nil\n}\n",
        ),
        (
            "pkg/app/app.go",
            "package app\n\nimport \"example.com/app/pkg/store\"\n\nfunc Persist(s store.Store) error {\n\treturn s.Save()\n}\n",
        ),
    ]);

    let load_callers = callers_of(&res, "pkg/a/a.go::Load");
    assert_eq!(
        load_callers,
        vec![("pkg/b/b.go", "pkg/b/b.go::Run")],
        "pkg/c/c.go local Load() must not falsely bind to pkg/a/a.go::Load"
    );

    let unrelated_save_callers = callers_of(&res, "pkg/noise/noise.go::Unrelated.Save");
    assert!(
        unrelated_save_callers.is_empty(),
        "store.Store interface dispatch must not falsely bind to noise.Unrelated.Save: {unrelated_save_callers:?}"
    );
}

#[test]
fn rust_direct_and_trait_caller_precision() {
    let res = resolve_files(&[
        (
            "src/lib.rs",
            "pub mod a;\npub mod b;\npub mod c;\npub mod codec;\n",
        ),
        ("src/a.rs", "pub fn verify() -> bool {\n    true\n}\n"),
        (
            "src/b.rs",
            "use crate::a::verify;\n\npub fn check() -> bool {\n    verify()\n}\n",
        ),
        (
            "src/c.rs",
            "pub fn shadowed() -> bool {\n    let verify = || false;\n    verify()\n}\n",
        ),
        (
            "src/codec.rs",
            "pub trait Codec {\n    fn encode(&self) -> usize;\n}\n\npub struct JsonCodec;\n\nimpl Codec for JsonCodec {\n    fn encode(&self) -> usize {\n        1\n    }\n}\n\npub struct Unrelated;\n\nimpl Unrelated {\n    pub fn encode(&self) -> usize {\n        2\n    }\n}\n\npub fn write_with(c: &dyn Codec) -> usize {\n    c.encode()\n}\n",
        ),
    ]);

    let verify_callers = callers_of(&res, "src/a.rs::verify");
    assert_eq!(
        verify_callers,
        vec![("src/b.rs", "src/b.rs::check")],
        "shadowed local closure in src/c.rs must not falsely bind to src/a.rs::verify"
    );

    let unrelated_encode_callers = callers_of(&res, "src/codec.rs::Unrelated.encode");
    assert!(
        unrelated_encode_callers.is_empty(),
        "dyn Codec::encode must not falsely bind to Unrelated::encode: {unrelated_encode_callers:?}"
    );
}

#[test]
fn typescript_direct_and_interface_caller_precision() {
    let res = resolve_files(&[
        (
            "src/validate.ts",
            "export function validateManifest(x: string): boolean {\n  return x.length > 0;\n}\n",
        ),
        (
            "src/runner.ts",
            "import { validateManifest } from './validate';\n\nexport function runCheck(x: string): boolean {\n  return validateManifest(x);\n}\n",
        ),
        (
            "src/unrelated.ts",
            "export function noise(obj: any): boolean {\n  return obj.validateManifest('x');\n}\n",
        ),
        (
            "src/iface.ts",
            "export interface Runner {\n  execute(): void;\n}\n\nexport class CliRunner implements Runner {\n  execute(): void {}\n}\n",
        ),
        (
            "src/other.ts",
            "export class Unrelated {\n  execute(): void {}\n}\n",
        ),
        (
            "src/app.ts",
            "import { Runner } from './iface';\n\nexport function start(r: Runner): void {\n  r.execute();\n}\n",
        ),
    ]);

    let validate_callers = callers_of(&res, "src/validate.ts::validateManifest");
    assert_eq!(
        validate_callers,
        vec![("src/runner.ts", "src/runner.ts::runCheck")],
        "untyped receiver in src/unrelated.ts must not falsely bind to src/validate.ts::validateManifest"
    );

    let unrelated_exec_callers = callers_of(&res, "src/other.ts::Unrelated.execute");
    assert!(
        unrelated_exec_callers.is_empty(),
        "Runner.execute must not falsely bind to Unrelated.execute: {unrelated_exec_callers:?}"
    );
}
