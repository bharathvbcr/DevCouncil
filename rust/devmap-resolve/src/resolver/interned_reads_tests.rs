//! What each lookup in an id-keyed table records.
//!
//! `tests/interned_reads_are_recorded.rs` shows the consequence for the reads
//! that decide an edge on their own. These lookups are followed by others that
//! notice the same edits, so what they record is asserted directly.

use super::deps::{self, DepRecordGuard, TableId};
use super::*;
use devmap_extract::extract_file;

fn index(sources: &[(&str, &str)]) -> Resolver {
    let extractions: Vec<Extraction> = sources
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver
}

/// The buckets `read` records.
fn recorded<T>(read: impl FnOnce() -> T) -> Vec<u64> {
    let guard = DepRecordGuard::push();
    read();
    guard.finish_sorted()
}

/// A supertype walk asks for the member of every type it reaches, by name.
#[test]
fn a_supertype_walk_records_the_member_it_asked_for() {
    let resolver = index(&[(
        "base.ts",
        "export class Base {\n  size = 1;\n  go() { return 1; }\n}\n",
    )]);
    let family = LangFamily::JsTs;
    let hit = recorded(|| {
        assert!(resolver
            .supertype_method(family, vec!["Base".to_string()], "go")
            .is_some());
    });
    assert!(hit.contains(&deps::bucket_id(
        TableId::TypeMethods,
        &(family, "Base", "go")
    )));
    // Neither the type nor the member need be a name the index has seen.
    let miss = recorded(|| resolver.supertype_method(family, vec!["Gone".to_string()], "absent"));
    assert!(miss.contains(&deps::bucket_id(
        TableId::TypeMethods,
        &(family, "Gone", "absent")
    )));
    let field = recorded(|| resolver.supertype_field(family, vec!["Base".to_string()], "size"));
    assert!(field.contains(&deps::bucket_id(
        TableId::TypeFields,
        &(family, "Base", "size")
    )));
}

/// "This type has no method" is an answer about the table, whether or not the
/// index has seen the name.
#[test]
fn asking_whether_a_type_has_any_method_records_the_table() {
    let resolver = index(&[("a.ts", "export class A { go() {} }\n")]);
    let table = deps::whole_bucket_id(TableId::TypeMethods);
    for name in ["A", "NeverSeen"] {
        let read = recorded(|| resolver.type_declares_any_method(LangFamily::JsTs, name));
        assert!(read.contains(&table), "{name}");
    }
}

/// `__all__` is a range of rows: a name added to it is in none of the buckets
/// of the names it lists now.
#[test]
fn reading_a_literal_all_records_the_table() {
    let resolver = index(&[
        ("listed.py", "__all__ = [\"f\"]\n\n\ndef f():\n    pass\n"),
        ("plain.py", "def g():\n    pass\n"),
    ]);
    let table = deps::whole_bucket_id(TableId::ScopeLocals);
    for (file, listed) in [("listed.py", true), ("plain.py", false), ("gone.py", false)] {
        let read = recorded(|| assert_eq!(resolver.python_literal_all(file).is_some(), listed));
        assert!(read.contains(&table), "{file}");
    }
}

/// The file and the method a Rust receiver's type leads to are read by their
/// text.
#[test]
fn a_rust_receiver_read_records_the_type_and_its_file() {
    let resolver = index(&[
        ("src/lib.rs", "pub mod types;\npub mod caller;\n"),
        (
            "src/types.rs",
            "pub struct Engine;\nimpl Engine {\n    pub fn go(&self) {}\n}\n",
        ),
        (
            "src/caller.rs",
            "use crate::types::Engine;\npub fn run(engine: Engine) {\n    engine.go();\n}\n",
        ),
    ]);
    for (file, known) in [("src/types.rs", true), ("src/gone.rs", false)] {
        let read = recorded(|| assert_eq!(resolver.interned_file(file).is_some(), known));
        assert!(
            read.contains(&deps::bucket_id(TableId::FileSymbols, file)),
            "{file}"
        );
    }
}
