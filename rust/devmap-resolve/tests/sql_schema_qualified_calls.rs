//! A SQL call that writes a schema binds only to a routine that schema can hold.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::Resolver;

fn callees(files: &[(&str, &str)]) -> Vec<String> {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let mut found: Vec<String> = resolver
        .resolve_all(&extractions)
        .unwrap()
        .edges
        .into_iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Calls)
        .map(|edge| format!("{} -> {}", edge.source_symbol, edge.target_symbol))
        .collect();
    found.sort();
    found
}

fn routine(name: &str, body: &str) -> String {
    format!("CREATE FUNCTION {name}(n int) RETURNS int AS $$ SELECT {body}; $$ LANGUAGE sql;\n")
}

/// `declared` in one file and `g` calling `call` in another, then both in one.
fn across_and_within(declared: &[&str], call: &str) -> (Vec<String>, Vec<String>) {
    let declarations: String = declared.iter().map(|name| routine(name, "1")).collect();
    let caller = routine("g", call);
    let across = callees(&[("f.sql", &declarations), ("g.sql", &caller)]);
    let within = callees(&[("f.sql", &format!("{declarations}{caller}"))]);
    (across, within)
}

fn none() -> (Vec<String>, Vec<String>) {
    (Vec::new(), Vec::new())
}

fn bound(name: &str) -> (Vec<String>, Vec<String>) {
    (
        vec![format!("g.sql::g -> f.sql::{name}")],
        vec![format!("f.sql::g -> f.sql::{name}")],
    )
}

#[test]
fn a_call_binds_to_the_routine_of_the_schema_it_writes() {
    assert_eq!(
        across_and_within(&["app.log_it"], "app.log_it(1)"),
        bound("log_it")
    );
    assert_eq!(
        across_and_within(&["App.Log_It"], "APP.LOG_IT(1)"),
        bound("Log_It")
    );
    assert_eq!(
        across_and_within(&["log_it"], "app.log_it(1)"),
        bound("log_it"),
        "a declaration without a schema can be in any"
    );
    assert_eq!(
        across_and_within(&["app.log_it"], "log_it(1)"),
        bound("log_it"),
        "a call without a schema can name any"
    );
}

#[test]
fn a_call_never_binds_to_a_routine_of_another_schema() {
    assert_eq!(
        across_and_within(&["audit.log_it"], "app.log_it(1)"),
        none()
    );
}

#[test]
fn the_written_schema_picks_between_two_declarations() {
    let audit = routine("audit.log_it", "1");
    let app = routine("app.log_it", "1");
    let plain = routine("log_it", "1");
    let caller = routine("g", "app.log_it(1)");
    let files = [
        ("audit.sql", audit.as_str()),
        ("app.sql", app.as_str()),
        ("plain.sql", plain.as_str()),
        ("g.sql", caller.as_str()),
    ];
    assert_eq!(callees(&files), ["g.sql::g -> app.sql::log_it"]);
    // The caller's own file declares the other one.
    let own = format!("{audit}{caller}");
    assert_eq!(
        callees(&[("app.sql", app.as_str()), ("g.sql", own.as_str())]),
        ["g.sql::g -> app.sql::log_it"]
    );
}

#[test]
fn a_system_schema_never_names_a_repository_routine() {
    for (declared, call) in [
        ("app.now", "pg_catalog.now()"),
        ("now", "pg_catalog.now()"),
        ("fn_x", "sys.fn_x(1)"),
        ("put_line", "dbms_output.put_line(1)"),
    ] {
        assert_eq!(across_and_within(&[declared], call), none(), "{call}");
    }
    assert_eq!(
        callees(&[("f.sql", &routine("app.lower", "pg_catalog.lower(n)"))]),
        Vec::<String>::new(),
        "a wrapper does not call itself"
    );
    assert_eq!(
        across_and_within(&["pg_temp.x"], "pg_temp.x(1)"),
        bound("x"),
        "a schema a declaration states is taken at its word"
    );
}
