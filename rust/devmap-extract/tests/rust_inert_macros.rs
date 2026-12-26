//! Which `macro_rules!` definitions, and which invocations' own tokens, can
//! declare nothing in the scope of the invocation. The resolver reads a scope
//! that holds a macro as unknown unless both say so, so every `None` and every
//! absence below is the cautious answer.

use devmap_extract::extract_file;
use devmap_extract::model::RustMacroFacts;

fn facts(source: &str) -> RustMacroFacts {
    extract_file("src/lib.rs", source)
        .rust_scope_facts
        .expect("scope facts")
        .macros
        .expect("macro facts")
}

/// `(name, invokes)` of every inert definition.
fn inert(source: &str) -> Vec<(String, Vec<String>)> {
    facts(source)
        .inert
        .into_iter()
        .map(|m| (m.name, m.invokes))
        .collect()
}

/// `plain_arguments` of the one statement or item macro of `source`.
fn plain(source: &str) -> Option<Vec<String>> {
    let facts = facts(source);
    assert_eq!(facts.calls.len(), 1, "{:?}", facts.calls);
    facts.calls[0].plain_arguments.clone()
}

#[test]
fn a_definition_that_only_calls_and_formats_is_inert() {
    assert_eq!(
        inert(
            "macro_rules! outln {\n    ($($a:tt)*) => {\n        $crate::write_stdout(format_args!(\"{}\\n\", format_args!($($a)*)))\n    };\n}\n"
        ),
        vec![("outln".to_string(), vec!["format_args".to_string()])]
    );
    assert_eq!(
        inert("macro_rules! push { ($v:expr, $x:expr) => { $v.push($x) }; () => {}; }\n"),
        vec![("push".to_string(), Vec::new())]
    );
}

#[test]
fn a_definition_with_a_declaring_keyword_is_not_inert() {
    for body in [
        "fn made() {}",
        "use $($t)+;",
        "let $i = 1;",
        "struct S;",
        "const N: u8 = 1;",
        "static N: u8 = 1;",
        "impl T for u8 {}",
        "mod m {}",
        "type A = u8;",
        "extern crate dep;",
        "macro_rules! inner { () => {}; }",
    ] {
        let source = format!("macro_rules! m {{ ($i:ident, $($t:tt)+) => {{ {body} }}; }}\n");
        assert!(inert(&source).is_empty(), "{body}");
    }
}

#[test]
fn a_keyword_inside_a_string_a_comment_or_a_lifetime_declares_nothing() {
    assert_eq!(
        inert(
            "macro_rules! m { () => { say(\"let fn use\", 'x'); /* struct */ keep::<&'static str>(); }; }\n"
        ),
        vec![("m".to_string(), Vec::new())]
    );
}

#[test]
fn a_pathed_or_caller_named_macro_in_a_definition_is_not_inert() {
    assert!(inert("macro_rules! m { () => { dep::make!() }; }\n").is_empty());
    assert!(inert("macro_rules! m { () => { $crate::make!() }; }\n").is_empty());
    assert!(inert("macro_rules! m { ($n:ident) => { $n!() }; }\n").is_empty());
}

#[test]
fn every_definition_of_a_name_in_the_file_must_be_inert() {
    assert!(inert(
        "mod a { macro_rules! m { () => { one() }; } }\nmod b { macro_rules! m { () => { fn two() {} }; } }\n"
    )
    .is_empty());
    assert_eq!(
        inert(
            "mod a { macro_rules! m { () => { one!() }; } }\nmod b { macro_rules! m { () => { two!() }; } }\n"
        ),
        vec![("m".to_string(), vec!["one".to_string(), "two".to_string()])]
    );
}

/// The grammar gives some words a kind of their own, and a comment may stand
/// between any two tokens. The macro is invoked all the same.
#[test]
fn a_macro_is_seen_whatever_word_names_it_and_whatever_comment_splits_it() {
    for (body, invoked) in [
        ("gen!($n);", "gen"),
        ("gen![$n];", "gen"),
        ("default! { $n }", "default"),
        ("str!($n);", "str"),
        ("u8!($n);", "u8"),
        ("r#make!($n);", "r#make"),
        ("make! /* why */ ($n);", "make"),
        ("make /* why */ !($n);", "make"),
        ("make! // why\n ($n);", "make"),
    ] {
        assert_eq!(
            inert(&format!(
                "macro_rules! m {{ ($n:ident) => {{ {body} }}; }}\n"
            )),
            vec![("m".to_string(), vec![invoked.to_string()])],
            "{body}"
        );
    }
    assert!(inert("macro_rules! m { () => { dep:: /* why */ make!() }; }\n").is_empty());
    assert_eq!(
        inert("macro_rules! m { ($a:expr) => { if !($a) { return !($a); } while !($a) {} }; }\n"),
        vec![("m".to_string(), Vec::new())]
    );
}

#[test]
fn an_invocation_says_whether_its_own_tokens_can_declare() {
    assert_eq!(
        plain("fn f() {\n    outln!(\"{} {}\", a, format!(\"{b}\"));\n}\n"),
        Some(vec!["format".to_string()])
    );
    assert_eq!(plain("fn f() {\n    outln!();\n}\n"), Some(Vec::new()));
    assert_eq!(plain("fn f() {\n    pass!(fn made() {});\n}\n"), None);
    assert_eq!(
        plain("fn f() {\n    pass!(use crate::other::made;);\n}\n"),
        None
    );
    assert_eq!(plain("fn f() {\n    pass!(let made = 1);\n}\n"), None);
    assert_eq!(plain("fn f() {\n    pass!(dep::make!());\n}\n"), None);
    assert_eq!(
        plain("fn f() {\n    pass!(x != y, !flag, \"let it be\");\n}\n"),
        Some(Vec::new())
    );
}
