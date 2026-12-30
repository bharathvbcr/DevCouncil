//! A lookup in an index table keyed by interned ids still records the text it
//! asked for, hit or miss.
//!
//! Each test resolves a tree, edits a file, and keeps the answer of every other
//! file whose recorded reads did not move, as the reuse cache does. The result
//! must be the cold build's of the edited tree. A read that is not recorded
//! leaves the reader's old edges in place.

use std::collections::{BTreeMap, BTreeSet};

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::{ResolutionLimits, Resolver};

type Rows = BTreeSet<String>;

fn index(extractions: &[Extraction]) -> Resolver {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    resolver
}

/// The call edges and unresolved rows of `reader`.
fn rows(result: &devmap_resolve::ResolutionResult, reader: &str) -> Rows {
    let edges = result
        .edges
        .iter()
        .filter(|edge| edge.source_file == reader)
        .map(|edge| {
            format!(
                "{} -> {} {:?} {:?}",
                edge.source_symbol, edge.target_symbol, edge.edge_kind, edge.resolution
            )
        });
    let unresolved = result
        .unresolved
        .iter()
        .filter(|row| row.source_file == reader)
        .map(|row| format!("{row:?}"));
    edges.chain(unresolved).collect()
}

/// Whether `reader`, which no edit touches, ends with a cold build's rows when
/// it is taken from the reuse cache wherever its recorded reads allow.
///
/// `edits` replaces a file, adds one, or removes one (`None`).
#[track_caller]
fn assert_reuse_matches_cold(
    before: &[(&str, &str)],
    edits: &[(&str, Option<&str>)],
    reader: &str,
) {
    let mut tree: BTreeMap<&str, &str> = before.iter().copied().collect();
    let extract = |tree: &BTreeMap<&str, &str>| -> Vec<Extraction> {
        tree.iter()
            .map(|(path, source)| extract_file(path, source))
            .collect()
    };
    let old = extract(&tree);
    let limits = ResolutionLimits::default();
    let first = index(&old)
        .resolve_all_with_limits_reusing(&old, limits, BTreeMap::new())
        .expect("first resolve");

    for &(path, source) in edits {
        assert_ne!(path, reader, "the reader is the file that is not edited");
        match source {
            Some(source) => tree.insert(path, source),
            None => tree.remove(path),
        };
    }
    let new = extract(&tree);
    let resolver = index(&new);
    let cold = resolver
        .resolve_all_with_limits_reusing(&new, limits, BTreeMap::new())
        .expect("cold resolve");
    assert_ne!(
        rows(&first.result, reader),
        rows(&cold.result, reader),
        "fixture: the edit must change what the reader resolves to"
    );

    let edited: BTreeSet<&str> = edits.iter().map(|(path, _)| *path).collect();
    let reused: BTreeMap<_, _> = first
        .produced
        .into_iter()
        .filter(|(path, file)| {
            tree.contains_key(path.as_str())
                && !edited.contains(path.as_str())
                && resolver.dependencies_match(&file.index_deps)
        })
        .collect();
    let kept = reused.contains_key(reader);
    let second = resolver
        .resolve_all_with_limits_reusing(&new, limits, reused)
        .expect("reusing resolve");
    assert_eq!(
        rows(&second.result, reader),
        rows(&cold.result, reader),
        "{reader} was {} and must match a cold build",
        if kept { "kept" } else { "resolved again" }
    );
}

/// `a.b.c` names one file of the tree until a second source root holds a file
/// of the same dotted path.
#[test]
fn a_second_file_of_a_dotted_module_path_reaches_its_importer() {
    assert_reuse_matches_cold(
        &[
            ("src/a/__init__.py", ""),
            ("src/a/b/__init__.py", ""),
            ("src/a/b/c.py", "def go():\n    return 1\n"),
            (
                "src/app.py",
                "import a.b.c\n\n\ndef run():\n    return a.b.c.go()\n",
            ),
        ],
        &[("lib/a/b/c.py", Some("other = 1\n"))],
        "src/app.py",
    );
}

/// `Base` is `real.Base` unless `from extra import *`, written after it, can
/// bind the name again. `extra` declares a `Base` in every version below.
const STAR_READER: &str = "from real import Base\nfrom extra import *\n\n\n\
     class Child(Base):\n    def run(self):\n        return self.go()\n";
const REAL: &str = "class Base:\n    def go(self):\n        return 1\n";
const EXTRA_BODY: &str = "def helper():\n    return 2\n\n\nclass Base:\n    other = 1\n";

fn assert_all_reaches_the_star_importer(before: &str, after: &str) {
    let extra = |all: &str| format!("{all}\n\n{EXTRA_BODY}");
    assert_reuse_matches_cold(
        &[
            ("real.py", REAL),
            ("extra.py", &extra(before)),
            ("app.py", STAR_READER),
        ],
        &[("extra.py", Some(&extra(after)))],
        "app.py",
    );
}

/// A name added to a literal `__all__` is a new answer for the file that
/// star-imports the module, though every name listed before is still listed.
#[test]
fn a_name_added_to_a_literal_all_reaches_the_star_importer() {
    assert_all_reaches_the_star_importer(
        "__all__ = [\"helper\"]",
        "__all__ = [\"helper\", \"Base\"]",
    );
}

/// So is the first `__all__` of a module that had none.
#[test]
fn a_new_literal_all_reaches_the_star_importer() {
    assert_all_reaches_the_star_importer("limit = 1", "__all__ = [\"helper\"]");
}

/// The method a call inherits is read under the base type's name.
#[test]
fn an_inherited_method_that_goes_reaches_the_subclass() {
    assert_reuse_matches_cold(
        &[
            (
                "base.ts",
                "export class Base {\n  go() { return 1; }\n  keep() { return 2; }\n}\n",
            ),
            (
                "child.ts",
                "import { Base } from './base';\n\
                 export class Child extends Base {\n  run() { return this.go(); }\n}\n",
            ),
        ],
        &[(
            "base.ts",
            Some("export class Base {\n  keep() { return 2; }\n}\n"),
        )],
        "child.ts",
    );
}

/// The method of a Rust receiver whose type is known by its home module.
#[test]
fn a_rust_method_that_moves_reaches_the_caller() {
    assert_reuse_matches_cold(
        &[
            (
                "src/lib.rs",
                "pub mod types;\npub mod first;\npub mod second;\npub mod caller;\n",
            ),
            ("src/types.rs", "pub struct Engine;\n"),
            (
                "src/first.rs",
                "use crate::types::Engine;\nimpl Engine {\n    pub fn go(&self) {}\n}\n",
            ),
            ("src/second.rs", "use crate::types::Engine;\n"),
            (
                "src/caller.rs",
                "use crate::types::Engine;\npub fn run(engine: Engine) {\n    engine.go();\n}\n",
            ),
        ],
        &[
            ("src/first.rs", Some("use crate::types::Engine;\n")),
            (
                "src/second.rs",
                Some("use crate::types::Engine;\nimpl Engine {\n    pub fn go(&self) {}\n}\n"),
            ),
        ],
        "src/caller.rs",
    );
}
