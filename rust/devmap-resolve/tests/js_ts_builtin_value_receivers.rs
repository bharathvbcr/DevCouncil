//! JS and TS builtin value-receiver classification tests.

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::model::{ResolutionResult, UnresolvedClass};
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

fn classes_for<'a>(
    resolution: &'a ResolutionResult,
    callee: &str,
    receiver: &str,
) -> Vec<&'a UnresolvedClass> {
    resolution
        .unresolved
        .iter()
        .filter(|row| row.callee_name == callee && row.receiver.as_deref() == Some(receiver))
        .map(|row| &row.class)
        .collect()
}

#[test]
fn ts_typed_and_constructed_builtin_value_receivers_classify_as_builtin() {
    let resolution = resolve(&[(
        "app.ts",
        r#"
const HUNK_HEADER_RE = /^@@ -(\d+)/;

export function process(
    capturedUrls: string[],
    collapsed: ReadonlySet<string>,
    version: string,
    lookup: Map<string, number>,
) {
    const revokedSet = new Set<string>();
    const seen = new Map<string, boolean>();
    capturedUrls.push("https://example.com");
    collapsed.has("root");
    version.split(".");
    lookup.get("k");
    revokedSet.has("dev-1");
    seen.set("k", true);
    HUNK_HEADER_RE.exec("@@ -1");
}
"#,
    )]);

    for (callee, receiver) in [
        ("push", "capturedUrls"),
        ("has", "collapsed"),
        ("split", "version"),
        ("get", "lookup"),
        ("has", "revokedSet"),
        ("set", "seen"),
        ("exec", "HUNK_HEADER_RE"),
    ] {
        let classes = classes_for(&resolution, callee, receiver);
        assert!(
            !classes.is_empty(),
            "expected unresolved row for {receiver}.{callee}"
        );
        for class in classes {
            assert!(
                matches!(class, UnresolvedClass::Builtin),
                "{receiver}.{callee} should be Builtin, got {class:?}"
            );
        }
    }
}

#[test]
fn ts_class_fields_this_receivers_classify_as_builtin() {
    let resolution = resolve(&[(
        "client.ts",
        r#"
export class ControlPlaneClient {
    private openApprovals: ReadonlyMap<string, number> = new Map();
    private listeners = new Set<string>();
    private queue: string[];

    constructor() {
        this.queue = [];
    }

    check(id: string) {
        this.openApprovals.get(id);
        this.listeners.add(id);
        this.queue.push(id);
    }
}
"#,
    )]);

    for (callee, receiver) in [
        ("get", "this.openApprovals"),
        ("add", "this.listeners"),
        ("push", "this.queue"),
    ] {
        let classes = classes_for(&resolution, callee, receiver);
        assert!(
            !classes.is_empty(),
            "expected unresolved row for {receiver}.{callee}"
        );
        for class in classes {
            assert!(
                matches!(class, UnresolvedClass::Builtin),
                "{receiver}.{callee} should be Builtin, got {class:?}"
            );
        }
    }
}

#[test]
fn js_literal_initializers_classify_as_builtin() {
    let resolution = resolve(&[(
        "cli.js",
        r#"
const RE = /foo/;

function splitPath(raw) {
    const entries = [];
    let cur = "";
    entries.push(cur.trim());
    RE.test(raw);
    return entries;
}
"#,
    )]);

    for (callee, receiver) in [("push", "entries"), ("trim", "cur"), ("test", "RE")] {
        let classes = classes_for(&resolution, callee, receiver);
        assert!(
            !classes.is_empty(),
            "expected unresolved row for {receiver}.{callee}"
        );
        for class in classes {
            assert!(
                matches!(class, UnresolvedClass::Builtin),
                "{receiver}.{callee} should be Builtin, got {class:?}"
            );
        }
    }
}

#[test]
fn corpus_declared_namesake_types_veto_jsts_builtin_classification() {
    let resolution = resolve(&[
        (
            "types.ts",
            r#"
export class Node {
    customNodeMethod() {}
}
export class Event {
    customEventMethod() {}
}
"#,
        ),
        (
            "use.ts",
            r#"
export function inspect(n: Node, e: Event) {
    n.missingMethod();
    e.missingEventCall();
}
"#,
        ),
    ]);

    for (callee, receiver) in [("missingMethod", "n"), ("missingEventCall", "e")] {
        let classes = classes_for(&resolution, callee, receiver);
        assert!(
            !classes.is_empty(),
            "expected unresolved row for {receiver}.{callee}"
        );
        for class in classes {
            assert!(
                !matches!(class, UnresolvedClass::Builtin),
                "corpus-declared namesake {receiver}.{callee} must be vetoed out of Builtin; got {class:?}"
            );
        }
    }
}
