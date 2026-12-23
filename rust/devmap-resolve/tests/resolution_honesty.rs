//! Nine shapes where a resolver is tempted to claim more than it knows.
//!
//! The ladder's tiers are evidence (`Resolution::confidence`), and every one of
//! these fixtures is a case where the wrong rung would look right: a bare name
//! that a method of the same name could absorb, an import that shadows a
//! builtin, two declarations of one class in one package, a re-export chain
//! whose middle file declares nothing, a route reached only through a
//! decorator, a receiver whose type is written two statements above the call
//! and then overwritten, `self.method()` declared only by a parent, a Go
//! interface method against a concrete method of the same name, and a
//! TypeScript default export renamed at the import.
//!
//! Four invariants are asserted over the whole corpus rather than per shape,
//! because the failure this hunts is an edge that is *individually* plausible:
//!
//! 1. Every emitted edge's `confidence` is exactly what its `Resolution`
//!    entitles it to — `Resolution::confidence` is the only mapping, and this
//!    re-derives it independently rather than calling it.
//! 2. No `DETERMINISTIC` edge without deterministic evidence: the declaration
//!    is in this very file, an import in this file names it, or the receiver's
//!    type is known and declares exactly one method of that name.
//! 3. Ambiguity never picks a winner. Where several files declare one name and
//!    nothing ties the call to any of them, the answer is the fan-out at
//!    `SPECULATIVE` or no edge — never one confident edge.
//! 4. A `DETERMINISTIC` edge names a target the *evidence* names: an
//!    `ImportScoped` edge must point at the file the import resolved to, and a
//!    `SameFile` edge must point at the calling file.

use devmap_extract::extract_file;
use devmap_extract::model::{Confidence, EdgeKind, Extraction};
use devmap_resolve::model::{Resolution, ResolutionResult};
use devmap_resolve::Resolver;

fn resolve(files: &[(&str, &str)]) -> (Vec<Extraction>, ResolutionResult) {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    (extractions, resolution)
}

/// The confidence each rung is entitled to, written out here rather than
/// obtained from `Resolution::confidence`. A test that asks the owner what the
/// answer is cannot catch the owner changing it.
fn entitled(resolution: &Resolution) -> Confidence {
    match resolution {
        Resolution::SameFile { .. }
        // X45. Go's package block spans the package's files, so a
        // package-level name is as certainly named as one in this very file.
        | Resolution::SamePackage { .. }
        | Resolution::ImportScoped { .. }
        | Resolution::ReceiverType { .. }
        | Resolution::Structural { .. } => Confidence::DETERMINISTIC,
        // One declaration of the name and nothing tying it to this file:
        // the same rung whether the name is an identifier or a selector.
        Resolution::UniqueGlobal { .. } | Resolution::UniqueNamespaced { .. } => Confidence::HIGH,
        Resolution::LanguageServer { .. } | Resolution::Scip { .. } => Confidence::HIGH,
        // Interface dispatch: each candidate is a possible runtime target.
        Resolution::Dispatch { .. } => Confidence::LOW,
        Resolution::AmbiguousGlobal { .. }
        | Resolution::CappedGlobal { .. }
        | Resolution::LanguageServerDispatch { .. }
        | Resolution::ScipDispatch { .. }
        | Resolution::Unresolved { .. } => Confidence::SPECULATIVE,
    }
}

/// A bare call that a same-named instance method could absorb.
const BARE_VS_METHOD: &[(&str, &str)] = &[
    (
        "svc.py",
        "class Service:\n    def process(self, rows):\n        return rows\n\n\n\
         def process(rows):\n    return rows\n",
    ),
    (
        "bare_caller.py",
        "from svc import Service\n\n\ndef run(rows):\n    return process(rows)\n",
    ),
];

/// An import that shadows a builtin. The import is a fact the author wrote, so
/// the call belongs to `shadowlib.len` — not to the builtin, and not nowhere.
const SHADOWED_BUILTIN: &[(&str, &str)] = &[
    ("shadowlib.py", "def len(rows):\n    return 0\n"),
    (
        "shadow_user.py",
        "from shadowlib import len\n\n\ndef count(rows):\n    return len(rows)\n",
    ),
];

/// Two files declaring the same class in one package.
const DUPLICATE_CLASS: &[(&str, &str)] = &[
    ("pkg/first.py", "class Widget:\n    pass\n"),
    ("pkg/second.py", "class Widget:\n    pass\n"),
    ("pkg/use.py", "def make():\n    return Widget()\n"),
];

/// A re-export chain: the file the import names declares nothing itself.
const REEXPORT_CHAIN: &[(&str, &str)] = &[
    ("chain/deep.py", "def target():\n    return 1\n"),
    ("chain/mid.py", "from chain.deep import target\n"),
    ("chain/top.py", "from chain.mid import target\n"),
    (
        "chain/app.py",
        "from chain.top import target\n\n\ndef go():\n    return target()\n",
    ),
];

/// A route reached only through a decorator.
const DECORATED_ROUTE: &[(&str, &str)] = &[
    (
        "web/routes.py",
        "from web.framework import app\n\n\n@app.route(\"/x\")\ndef handler():\n    return 1\n",
    ),
    (
        "web/framework.py",
        "class App:\n    def route(self, path):\n        return path\n\n\napp = App()\n",
    ),
];

/// A receiver whose type is written two statements above the call — and, in the
/// second function, overwritten before it. Both types declare `start`.
const RECEIVER_FROM_ASSIGNMENT: &[(&str, &str)] = &[
    (
        "recv/engines.py",
        "class Engine:\n    def start(self):\n        return 1\n\n\n\
         class Other:\n    def start(self):\n        return 2\n",
    ),
    (
        "recv/drive.py",
        "from recv.engines import Engine, Other\n\n\n\
         def go():\n    e = Engine()\n    n = 0\n    return e.start()\n\n\n\
         def reassigned():\n    e = Engine()\n    e = Other()\n    return e.start()\n",
    ),
];

/// `self.helper()` in a subclass whose parent declares the method.
const INHERITED_SELF_CALL: &[(&str, &str)] = &[
    (
        "inherit/base.py",
        "class Base:\n    def helper(self):\n        return 1\n",
    ),
    (
        "inherit/child.py",
        "from inherit.base import Base\n\n\nclass Child(Base):\n    def run(self):\n        \
         return self.helper()\n",
    ),
];

/// A Go interface method against a concrete method of the same name.
const GO_INTERFACE_METHOD: &[(&str, &str)] = &[
    (
        "geo/shape.go",
        "package geo\n\ntype Shape interface {\n\tArea() float64\n}\n\n\
         type Square struct{ side float64 }\n\n\
         func (s Square) Area() float64 { return s.side * s.side }\n",
    ),
    (
        "geo/measure.go",
        "package geo\n\nfunc Measure(s Shape) float64 { return s.Area() }\n",
    ),
];

/// A TypeScript default export renamed at the import.
const TS_DEFAULT_RENAMED: &[(&str, &str)] = &[
    (
        "ts/widget.ts",
        "export default function widget() {\n  return 1;\n}\n",
    ),
    (
        "ts/app.ts",
        "import renamed from \"./widget\";\n\nexport function go() {\n  return renamed();\n}\n",
    ),
];

fn whole_corpus() -> Vec<(&'static str, &'static str)> {
    let mut files = Vec::new();
    for group in [
        BARE_VS_METHOD,
        SHADOWED_BUILTIN,
        DUPLICATE_CLASS,
        REEXPORT_CHAIN,
        DECORATED_ROUTE,
        RECEIVER_FROM_ASSIGNMENT,
        INHERITED_SELF_CALL,
        GO_INTERFACE_METHOD,
        TS_DEFAULT_RENAMED,
    ] {
        files.extend_from_slice(group);
    }
    files
}

#[test]
fn every_edge_over_the_hard_shapes_claims_only_what_its_rung_entitles_it_to() {
    let (_, result) = resolve(&whole_corpus());
    assert!(
        result.edges.len() > 20,
        "the fixture must actually exercise the ladder, got {} edges",
        result.edges.len()
    );
    for edge in &result.edges {
        let resolution = edge
            .resolution
            .as_deref()
            .expect("every emitted edge names its evidence");
        assert_eq!(
            edge.confidence,
            entitled(resolution),
            "{} -> {} ({:?}) claims {:?} on evidence {:?}",
            edge.source_symbol,
            edge.target_symbol,
            edge.edge_kind,
            edge.confidence,
            resolution
        );
    }
}

/// The one-directional statement of the same rule, so a resolution variant
/// added later cannot quietly join the deterministic tier.
#[test]
fn no_deterministic_edge_exists_without_deterministic_evidence() {
    let (_, result) = resolve(&whole_corpus());
    for edge in &result.edges {
        if edge.confidence != Confidence::DETERMINISTIC {
            continue;
        }
        let resolution = edge.resolution.as_deref().expect("evidence");
        assert!(
            matches!(
                resolution,
                Resolution::SameFile { .. }
                    // X45. Admitted deliberately, and this list is where that
                    // decision is recorded: Go's spec puts a package-level
                    // identifier in scope, unqualified, throughout the package,
                    // so the package clause at the top of both files names the
                    // target as certainly as a declaration in this one does.
                    | Resolution::SamePackage { .. }
                    | Resolution::ImportScoped { .. }
                    | Resolution::ReceiverType { .. }
                    | Resolution::Structural { .. }
            ),
            "a certainty was claimed on {resolution:?} for {} -> {}",
            edge.source_symbol,
            edge.target_symbol
        );
    }
}

/// A deterministic edge must point where its evidence points. `SameFile` that
/// names another file, or `ImportScoped` that names a file the import did not
/// resolve to, is the tier being right about the rung and wrong about the
/// target — which reads to every consumer as a certainty.
#[test]
fn a_deterministic_edge_names_the_target_its_evidence_names() {
    let (_, result) = resolve(&whole_corpus());
    for edge in &result.edges {
        match edge.resolution.as_deref() {
            Some(Resolution::SameFile { target_file, .. }) => assert_eq!(
                (&edge.target_file, &edge.source_file),
                (target_file, target_file),
                "a SameFile edge that leaves its file: {edge:?}"
            ),
            // X45. The package block reaches *other* files of the package, so
            // unlike `SameFile` this one must leave its file — and land on the
            // file its evidence names.
            Some(Resolution::SamePackage { target_file, .. }) => {
                assert_eq!(
                    &edge.target_file, target_file,
                    "a SamePackage edge pointing away from the declaring file: {edge:?}"
                );
                assert_ne!(
                    &edge.target_file, &edge.source_file,
                    "a SamePackage edge inside one file: the same-file rung owns \
                     that, and it applies scope tests this one does not: {edge:?}"
                );
            }
            Some(Resolution::ImportScoped { target_file, .. }) => assert_eq!(
                &edge.target_file, target_file,
                "an ImportScoped edge pointing away from the import's target: {edge:?}"
            ),
            Some(Resolution::ReceiverType { target_file, .. }) => assert_eq!(
                &edge.target_file, target_file,
                "a ReceiverType edge pointing away from the receiver's type: {edge:?}"
            ),
            // Not a resolved reference: the synthetic package node a Go file
            // declares itself a member of. It still has to point where its
            // evidence points.
            Some(Resolution::Structural { target_file, .. }) => assert_eq!(
                &edge.target_file, target_file,
                "a structural edge pointing away from the node it names: {edge:?}"
            ),
            _ => {}
        }
    }
}

/// Two files declare `Widget` and nothing ties `pkg/use.py` to either. The
/// honest answers are the fan-out at `SPECULATIVE` or no edge at all; the one
/// answer that must never appear is a single confident edge to one of them.
#[test]
fn ambiguity_never_picks_a_winner() {
    let (_, result) = resolve(DUPLICATE_CLASS);
    let picks: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| edge.source_file == "pkg/use.py" && edge.target_symbol.contains("Widget"))
        .collect();
    for edge in &picks {
        assert_eq!(
            edge.confidence,
            Confidence::SPECULATIVE,
            "one of two equally-matching declarations was chosen with confidence: {edge:?}"
        );
        assert!(
            matches!(
                edge.resolution.as_deref(),
                Some(Resolution::AmbiguousGlobal { .. })
            ),
            "a pick among equals must name itself ambiguous: {edge:?}"
        );
    }
    if picks.len() == 1 {
        panic!(
            "a single edge for a name two files declare is a winner picked in \
             all but name: {:?}",
            picks[0]
        );
    }
}

/// A bare name that exists only in another language family must not become a
/// `UniqueGlobal` edge. That is the SC9 shape: a confidently wrong cross-family
/// call that cannot exist at runtime.
#[test]
fn a_unique_bare_name_in_another_family_is_not_unique_global() {
    let (_, result) = resolve(&[
        (
            "only.go",
            "package only\n\nfunc process(x int) int { return x }\n",
        ),
        ("app.py", "def main():\n    return process(1)\n"),
    ]);
    let crossing: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| {
            edge.edge_kind == EdgeKind::Calls
                && edge.source_file.ends_with(".py")
                && edge.target_file.ends_with(".go")
        })
        .collect();
    assert!(
        crossing.is_empty(),
        "a Python bare call must not UniqueGlobal-bind to a Go function: {crossing:#?}"
    );
    assert!(
        result
            .unresolved
            .iter()
            .any(|site| site.callee_name == "process" && site.source_file.ends_with(".py")),
        "the unresolvable call must stay in the ledger, not vanish: {:#?}",
        result
            .unresolved
            .iter()
            .map(|u| (&u.source_file, &u.callee_name))
            .collect::<Vec<_>>()
    );
}

/// The import is a fact the author wrote, so a name that shadows a builtin
/// belongs to the imported module. Dropping it would leave `shadowlib.len`
/// looking uncalled.
#[test]
fn an_import_that_shadows_a_builtin_still_binds_to_the_import() {
    let (_, result) = resolve(SHADOWED_BUILTIN);
    let edge = result
        .edges
        .iter()
        .find(|edge| {
            edge.source_file == "shadow_user.py"
                && edge.edge_kind == EdgeKind::Calls
                && edge.target_file == "shadowlib.py"
        })
        .unwrap_or_else(|| {
            panic!(
                "the shadowed call resolved to nothing: {:?}",
                result
                    .edges
                    .iter()
                    .filter(|edge| edge.source_file == "shadow_user.py")
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(
        edge.confidence,
        Confidence::DETERMINISTIC,
        "an import statement in this file naming the target is a fact: {edge:?}"
    );
}

/// Written imports shadow the builtin table even when their target is outside
/// the indexed corpus. Otherwise an unresolved local import can be hidden in
/// the explained builtin count.
#[test]
fn an_imported_builtin_name_keeps_its_written_external_origin() {
    for (path, source, name, module) in [
        (
            "external.py",
            "from outside_lib import len\ndef run(rows):\n    return len(rows)\n",
            "len",
            "outside_lib",
        ),
        (
            "external.js",
            "import { parseInt } from 'outside-lib';\nexport function run(x) { return parseInt(x); }\n",
            "parseInt",
            "outside-lib",
        ),
    ] {
        let (_, result) = resolve(&[(path, source)]);
        let calls: Vec<_> = result.unresolved.iter().filter(|row| {
            row.kind == devmap_resolve::model::UnresolvedKind::Call && row.callee_name == name
        }).collect();
        assert_eq!(calls.len(), 1, "the imported call must retain one ledger site: {result:?}");
        assert_eq!(calls[0].class, devmap_resolve::model::UnresolvedClass::External {
            module: module.to_string(),
        }, "the source import outranks the builtin table in {path}");
    }
}

#[test]
fn a_missing_relative_import_of_a_builtin_name_remains_an_index_gap() {
    for (path, source, name) in [
        (
            "pkg/local.py",
            "from .missing import len\ndef run(rows):\n    return len(rows)\n",
            "len",
        ),
        (
            "pkg/local.js",
            "import { parseInt } from './missing';\nexport function run(x) { return parseInt(x); }\n",
            "parseInt",
        ),
    ] {
        let (_, result) = resolve(&[(path, source)]);
        let calls: Vec<_> = result.unresolved.iter().filter(|row| {
            row.kind == devmap_resolve::model::UnresolvedKind::Call && row.callee_name == name
        }).collect();
        assert_eq!(calls.len(), 1, "the missing local call must retain one ledger site: {result:?}");
        assert_eq!(calls[0].class, devmap_resolve::model::UnresolvedClass::Unresolved,
            "a missing repo-relative import cannot be explained as a builtin in {path}");
    }
}

#[test]
fn a_local_callback_still_shadows_an_imported_builtin_name() {
    let (_, result) = resolve(&[(
        "callback.py",
        "from outside_lib import len\ndef run(len, rows):\n    return len(rows)\n",
    )]);
    let calls: Vec<_> = result
        .unresolved
        .iter()
        .filter(|row| {
            row.kind == devmap_resolve::model::UnresolvedKind::Call && row.callee_name == "len"
        })
        .collect();
    assert_eq!(calls.len(), 1, "the callback remains a ledger site");
    assert_eq!(
        calls[0].class,
        devmap_resolve::model::UnresolvedClass::LocalBinding
    );
}

#[test]
fn unshadowed_builtin_names_keep_their_language_origin() {
    for (path, source, name) in [
        (
            "builtin.py",
            "def run(rows):\n    return len(rows)\n",
            "len",
        ),
        (
            "builtin.js",
            "export function run(x) { return parseInt(x); }\n",
            "parseInt",
        ),
    ] {
        let (_, result) = resolve(&[(path, source)]);
        let calls: Vec<_> = result
            .unresolved
            .iter()
            .filter(|row| {
                row.kind == devmap_resolve::model::UnresolvedKind::Call && row.callee_name == name
            })
            .collect();
        assert_eq!(calls.len(), 1, "the builtin remains a ledger site");
        assert_eq!(
            calls[0].class,
            devmap_resolve::model::UnresolvedClass::Builtin
        );
    }
}

#[test]
fn a_self_value_is_not_explained_as_a_rust_module_path() {
    for (path, source, name) in [
        (
            "self_value.py",
            "class Example:\n    def run(self):\n        def nested():\n            return self.missing()\n        return nested()\n",
            "missing",
        ),
        (
            "src/self_value.rs",
            "pub struct Example { pub field: u32 }\nimpl Example { pub fn run(&self) -> u32 { self.missing } }\n",
            "missing",
        ),
        (
            "src/self_import_gap.rs",
            "use self::omitted::Type;\npub struct Example { pub field: u32 }\nimpl Example { pub fn run(&self) -> u32 { self.missing } }\n",
            "missing",
        ),
    ] {
        let (_, result) = resolve(&[(path, source)]);
        let rows: Vec<_> = result.unresolved.iter().filter(|row| {
            row.callee_name == name && row.receiver.as_deref() == Some("self")
        }).collect();
        assert!(!rows.is_empty(), "fixture must exercise the unresolved self receiver in {path}");
        assert!(rows.iter().all(|row| row.class != devmap_resolve::model::UnresolvedClass::ModulePath),
            "self is a value, not proof of an unresolved Rust module: {rows:?}");
    }
}
