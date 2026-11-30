//! The C-family `using` rungs file a bare-name miss through the same
//! `bare_name_miss` as the global ladder, so a miss where the caller's file
//! may have lost a declaration to the parse is `unresolved`, not
//! `no_namesake` (see `a_lost_declaration_is_not_no_namesake`).
//!
//! Track A's C# and C++ `using` verdicts were written against the one-argument
//! `bare_name_miss(name)`; merged onto main they pass the caller's file. This
//! pins that for the C# `global using` rung, which fails closed to
//! `Unmodelled` and so reaches `bare_name_miss` for every bare call.

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::Resolver;

fn class_of(path: &str, source: &str, caller: &str, name: &str) -> (Extraction, String) {
    let extraction = extract_file(path, source);
    let extractions = vec![extraction];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).unwrap();
    let classes: Vec<&str> = result
        .unresolved
        .iter()
        .filter(|u| u.source_symbol == caller && u.callee_name == name)
        .map(|u| u.class.label())
        .collect();
    assert_eq!(
        classes.len(),
        1,
        "one ledger row for {name} from {caller}: {:?}",
        result
            .unresolved
            .iter()
            .map(|u| (&u.source_symbol, &u.callee_name, u.class.label()))
            .collect::<Vec<_>>()
    );
    let class = classes[0].to_string();
    (extractions.into_iter().next().unwrap(), class)
}

const CALLER: &str = "global using System;\n\nnamespace App\n{\n    public class A\n    {\n        public int Caller()\n        {\n            return HelperLost(1);\n        }\n";

#[test]
fn a_global_using_miss_in_a_file_that_lost_a_declaration_is_unresolved() {
    let src = format!(
        "{CALLER}\n        public int Broken()\n        {{\n            int[] x = {{\n            return 0;\n        }}\n\n        public int HelperLost(int a) {{ return a; }}\n    }}\n}}\n"
    );
    let (extraction, class) = class_of("App/A.cs", &src, "App/A.cs::A.Caller", "HelperLost");
    assert!(
        !extraction.symbols.iter().any(|s| s.name == "HelperLost"),
        "the premise is a lost declaration, but HelperLost was extracted"
    );
    assert!(
        extraction.parse_outcome.may_have_lost_declarations(),
        "{:?}",
        extraction.parse_outcome
    );
    assert_eq!(class, "unresolved");
}

#[test]
fn a_global_using_miss_in_a_clean_file_is_still_no_namesake() {
    let src = format!("{CALLER}    }}\n}}\n");
    let (extraction, class) = class_of("App/A.cs", &src, "App/A.cs::A.Caller", "HelperLost");
    assert!(!extraction.parse_outcome.may_have_lost_declarations());
    assert_eq!(class, "no_namesake");
}
