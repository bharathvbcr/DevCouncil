//! Symbol ids in exactly the form the scorer joins on: `<file>::<qualified
//! name>`, taken from the extractor that names DevMap's own nodes, and the
//! file path itself for a site outside any function.

use std::path::Path;

use rustlabel::namer::Namer;
use rustlabel::sites::scan;

const SOURCE: &str = "static TABLE: Option<u8> = init();\ntrait Speak {\n    fn speak(&self);\n}\nstruct Dog;\nimpl Speak for Dog {\n    fn speak(&self) {}\n}\nmod m {\n    pub fn helper() {}\n}\nfn top() {\n    fn inner() {}\n    let f = || helper();\n}\n";

fn namer() -> Namer {
    Namer::new(&[("lib.rs".to_string(), SOURCE.to_string())])
}

fn at(needle: &str) -> usize {
    SOURCE.find(needle).expect(needle)
}

#[test]
fn a_site_is_named_for_the_innermost_function_around_it() {
    let n = namer();
    assert_eq!(n.caller_at("lib.rs", at("helper();")), "lib.rs::top");
    // Inside the nested function the nested function is the caller.
    assert_eq!(
        n.caller_at("lib.rs", at("inner() {}") + 4),
        "lib.rs::top.inner"
    );
}

#[test]
fn a_site_outside_every_function_is_the_file() {
    let n = namer();
    assert_eq!(n.caller_at("lib.rs", at("init()")), "lib.rs");
    assert_eq!(n.caller_at("unknown.rs", 0), "unknown.rs");
}

#[test]
fn a_declaration_is_named_by_its_type_for_an_impl_and_its_trait_for_a_declaration() {
    let n = namer();
    let facts = scan(SOURCE, false).unwrap();
    let id_of = |needle: &str, nth: usize| {
        let byte = SOURCE.match_indices(needle).nth(nth).unwrap().0;
        assert!(facts.fn_decls.contains_key(&byte), "{needle}#{nth}");
        n.target_at("lib.rs", byte, facts.fn_decls[&byte].name.as_str())
    };
    let trait_decl = id_of("speak(&self);", 0).unwrap();
    assert_eq!(trait_decl.id, "lib.rs::Speak.speak");
    assert!(trait_decl.is_method);
    let impl_method = id_of("speak(&self) {}", 0).unwrap();
    assert_eq!(impl_method.id, "lib.rs::Dog.speak");
    assert!(impl_method.is_method);
    let free = id_of("helper", 0).unwrap();
    assert_eq!(free.id, "lib.rs::helper");
    assert!(!free.is_method);
}

#[test]
fn a_position_in_no_function_has_no_target() {
    let n = namer();
    assert!(n.target_at("lib.rs", at("Option"), "Option").is_none());
    assert!(n.target_at("nowhere.rs", 0, "main").is_none());
}

/// The extractor names each target, and it can miss a declaration that
/// tree-sitter's scan found. Then the innermost function around the name's byte
/// is the *enclosing* function. A position inside `top` stands in for such a
/// missed declaration: asked for `inner_missed`, the namer must say it has no
/// target, not name `top`.
#[test]
fn a_declaration_the_extractor_missed_is_not_named_after_the_function_around_it() {
    let n = namer();
    let inside_top = at("let f");
    assert_eq!(n.caller_at("lib.rs", inside_top), "lib.rs::top");
    assert_eq!(n.target_at("lib.rs", inside_top, "inner_missed"), None);
    // The enclosing function's own name still names it.
    assert_eq!(
        n.target_at("lib.rs", at("top()"), "top").map(|t| t.id),
        Some("lib.rs::top".to_string())
    );
}

/// On every Rust file of the committed accuracy fixture, every declaration
/// name the scan finds is named for that same function. If one were not, the
/// fix in `target_at` would change `rust.labels.json`, and only the golden
/// test (which needs rust-analyzer) would notice.
#[test]
fn every_declaration_in_the_rust_fixture_is_named_for_itself() {
    fn rust_files(dir: &Path, root: &Path, out: &mut Vec<(String, String)>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                rust_files(&path, root, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.push((rel, std::fs::read_to_string(&path).unwrap()));
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/accuracy/rust");
    let mut files = Vec::new();
    rust_files(&root, &root, &mut files);
    assert!(
        files.len() > 100,
        "the fixture shrank: {} files",
        files.len()
    );
    let n = Namer::new(&files);
    let mut declarations = 0;
    let mut unnamed = Vec::new();
    for (path, source) in &files {
        let facts = scan(source, false).unwrap();
        for (byte, decl) in &facts.fn_decls {
            declarations += 1;
            if n.target_at(path, *byte, &decl.name).is_none() {
                unnamed.push(format!("{path}:{byte} {}", decl.name));
            }
        }
    }
    assert!(
        declarations > 100,
        "only {declarations} declarations scanned"
    );
    assert!(unnamed.is_empty(), "{unnamed:#?}");
}

#[test]
fn every_callable_and_file_is_listed_for_coverage() {
    let n = namer();
    let callers: Vec<&str> = n.callers().collect();
    for want in [
        "lib.rs",
        "lib.rs::Speak.speak",
        "lib.rs::Dog.speak",
        "lib.rs::helper",
        "lib.rs::top",
        "lib.rs::top.inner",
    ] {
        assert!(callers.contains(&want), "{want} not in {callers:?}");
    }
}
