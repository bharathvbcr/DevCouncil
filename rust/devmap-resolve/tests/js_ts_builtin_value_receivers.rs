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

#[test]
fn record_receiver_is_not_classified_as_builtin_while_record_type_is() {
    let resolution = resolve(&[(
        "rec.ts",
        r#"
export function run() {}
export function invoke(callbacks: Record<string, () => void>) {
    callbacks.run();
}
"#,
    )]);

    let member_classes = classes_for(&resolution, "run", "callbacks");
    assert!(
        !member_classes.is_empty(),
        "expected unresolved row for callbacks.run"
    );
    for class in member_classes {
        assert!(
            !matches!(class, UnresolvedClass::Builtin),
            "Record-typed receiver callbacks.run must not be Builtin; got {class:?}"
        );
    }

    let type_ref = resolution
        .unresolved
        .iter()
        .find(|row| row.callee_name == "Record" && row.receiver.is_none())
        .expect("expected Record type-position unresolved row");
    assert!(
        matches!(type_ref.class, UnresolvedClass::Builtin),
        "Record in type position should remain Builtin, got {:?}",
        type_ref.class
    );
}

#[test]
fn literal_initializer_reassigned_to_custom_or_factory_does_not_stay_builtin() {
    let resolution = resolve(&[(
        "reassign.ts",
        r#"
export class Custom {
    run() {}
}
export function push() {}
export function makeOther(): any { return {}; }

export function reassignedToCustom() {
    let xs: any = [];
    xs = new Custom();
    xs.run();
}

export function reassignedToFactory() {
    let ys = [];
    ys = makeOther();
    ys.push(1);
}
"#,
    )]);

    assert!(
        resolution.edges.iter().any(|e| {
            e.source_symbol.ends_with("::reassignedToCustom")
                && e.target_symbol.ends_with("::Custom.run")
        }),
        "expected reassignedToCustom -> Custom.run edge, got {:?}",
        resolution.edges
    );

    let ys_classes = classes_for(&resolution, "push", "ys");
    assert!(
        !ys_classes.is_empty(),
        "expected unresolved row for ys.push"
    );
    for class in ys_classes {
        assert!(
            !matches!(class, UnresolvedClass::Builtin),
            "ys reassigned to factory call must not be Builtin; got {class:?}"
        );
    }
}

#[test]
fn constructor_derived_field_type_is_invalidated_by_conflicting_call_assignment() {
    let resolution = resolve(&[(
        "conflict.ts",
        r#"
export function has() {}
export function factory(): any { return {}; }

export class Holder {
    private field;
    private annotated: Set<string>;

    constructor() {
        this.field = new Set();
        this.field = factory();
        this.annotated = factory();
    }

    check() {
        this.field.has("x");
        this.annotated.has("x");
    }
}
"#,
    )]);

    let field_classes = classes_for(&resolution, "has", "this.field");
    assert!(
        !field_classes.is_empty(),
        "expected unresolved row for this.field.has"
    );
    for class in field_classes {
        assert!(
            !matches!(class, UnresolvedClass::Builtin),
            "conflicting call assignment must invalidate constructor-derived this.field; got {class:?}"
        );
    }

    let annotated_classes = classes_for(&resolution, "has", "this.annotated");
    assert!(
        !annotated_classes.is_empty(),
        "expected unresolved row for this.annotated.has"
    );
    for class in annotated_classes {
        assert!(
            matches!(class, UnresolvedClass::Builtin),
            "explicit Set<string> annotation must survive call assignment; got {class:?}"
        );
    }
}

#[test]
fn qualified_imported_constructor_is_not_classified_as_builtin() {
    let resolution = resolve(&[(
        "ns.ts",
        r#"
import * as custom from 'outside';
export function has() {}

export function check() {
    const s = new custom.Set();
    s.has("x");
}
"#,
    )]);

    let classes = classes_for(&resolution, "has", "s");
    assert!(!classes.is_empty(), "expected unresolved row for s.has");
    for class in classes {
        assert!(
            !matches!(class, UnresolvedClass::Builtin),
            "new custom.Set() must not classify s.has as Builtin; got {class:?}"
        );
    }
}

#[test]
fn module_binding_does_not_type_untyped_instance_field() {
    let resolution = resolve(&[(
        "field_isolation.ts",
        r#"
const queue = [];
export function push() {}

export class Worker {
    queue;
    init(value) {
        this.queue = value;
    }
    run() {
        this.queue.push(1);
    }
}
"#,
    )]);

    let classes = classes_for(&resolution, "push", "this.queue");
    assert!(
        !classes.is_empty(),
        "expected unresolved row for this.queue.push"
    );
    for class in classes {
        assert!(
            !matches!(class, UnresolvedClass::Builtin),
            "module-scope const queue = [] must not type this.queue; got {class:?}"
        );
    }
}

#[test]
fn anonymous_callback_literal_does_not_type_outer_parameter() {
    let resolution = resolve(&[(
        "callback_scope.ts",
        r#"
export function run() {}
export function outer(xs, items) {
    items.forEach(() => {
        const xs = [];
    });
    xs.run();
}
"#,
    )]);

    let classes = classes_for(&resolution, "run", "xs");
    assert!(!classes.is_empty(), "expected unresolved row for xs.run");
    for class in classes {
        assert!(
            !matches!(class, UnresolvedClass::Builtin),
            "callback-local xs = [] must not type outer parameter xs; got {class:?}"
        );
    }
}

#[test]
fn nested_constructor_in_array_field_does_not_poison_array_field() {
    let resolution = resolve(&[(
        "nested_init.ts",
        r#"
export function push() {}
export class App {
    values = [new Map()];
    run() {
        this.values.push(1);
    }
}
"#,
    )]);

    let classes = classes_for(&resolution, "push", "this.values");
    assert!(
        !classes.is_empty(),
        "expected unresolved row for this.values.push"
    );
    for class in classes {
        assert!(
            matches!(class, UnresolvedClass::Builtin),
            "this.values = [new Map()] should stay Array (Builtin); got {class:?}"
        );
    }
}

#[test]
fn class_field_initializer_does_not_poison_same_named_field_in_sibling_class() {
    let resolution = resolve(&[(
        "fieldleak.ts",
        r#"
export class EngineA {
    run(): number { return 1; }
}
export class EngineB {
    run(): number { return 2; }
}
export class HolderA {
    engine: EngineA = new EngineA();
    go(): number { return this.engine.run(); }
}
export class HolderB {
    engine;
    constructor() { this.engine = new EngineB(); }
    go(): number { return this.engine.run(); }
}
"#,
    )]);

    assert!(
        resolution.edges.iter().any(|e| {
            e.source_symbol.ends_with("::HolderB.go") && e.target_symbol.ends_with("::EngineB.run")
        }),
        "expected HolderB.go -> EngineB.run edge, got {:?}",
        resolution.edges
    );
}
