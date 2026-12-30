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

/// PostgreSQL looks in `pg_catalog` before any schema of the user's, so a bare
/// builtin name is the builtin in whichever file the namesake is declared.
#[test]
fn a_bare_builtin_name_is_the_builtin_in_every_file() {
    for call in ["lower(n)", "LOWER(n)"] {
        assert_eq!(across_and_within(&["lower"], call), none(), "{call}");
        assert_eq!(
            callees(&[("f.sql", &routine("app.lower", call))]),
            Vec::<String>::new(),
            "{call}: a wrapper does not call itself"
        );
    }
    assert_eq!(
        across_and_within(&["app.lower"], "app.lower(n)"),
        bound("lower"),
        "a written schema still names the repository's own"
    );
}

/// Letter case does not tell two routines apart, so neither spelling of the call
/// may pick one of them.
#[test]
fn a_namesake_that_differs_in_case_leaves_the_call_open() {
    let (lower, upper) = (routine("add_one", "1"), routine("ADD_ONE", "1"));
    for call in ["add_one(1)", "ADD_ONE(1)", "Add_One(1)"] {
        let caller = routine("g", call);
        assert!(
            callees(&[
                ("a.sql", lower.as_str()),
                ("b.sql", upper.as_str()),
                ("g.sql", caller.as_str()),
            ])
            .iter()
            .all(|edge| !edge.starts_with("g.sql")),
            "{call} across files"
        );
        let one_file = format!("{lower}{upper}{caller}");
        assert_eq!(
            callees(&[("f.sql", one_file.as_str())]),
            Vec::<String>::new(),
            "{call} in one file"
        );
    }
}

fn trigger(name: &str, routine: &str) -> String {
    format!("CREATE TRIGGER {name} BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION {routine}();\n")
}

fn trigger_function(name: &str) -> String {
    format!(
        "CREATE FUNCTION {name}() RETURNS trigger AS $$ BEGIN RETURN NEW; END; $$ LANGUAGE plpgsql;\n"
    )
}

/// A trigger fires on its table. No statement calls one by name, so its name
/// never takes a call from the function it is named after.
#[test]
fn a_trigger_is_never_what_a_call_names() {
    let function = trigger_function("set_updated_at");
    for called in ["set_updated_at", "public.set_updated_at", "SET_UPDATED_AT"] {
        let fires = trigger("set_updated_at", called);
        assert_eq!(
            callees(&[("fn.sql", function.as_str()), ("tr.sql", fires.as_str())]),
            ["tr.sql::set_updated_at -> fn.sql::set_updated_at"],
            "{called}"
        );
        assert_eq!(
            callees(&[("tr.sql", fires.as_str())]),
            Vec::<String>::new(),
            "{called}: a trigger whose function is not indexed calls nothing"
        );
    }
    let stated = trigger_function("public.set_updated_at");
    let fires = trigger("set_updated_at", "public.set_updated_at");
    assert_eq!(
        callees(&[("fn.sql", stated.as_str()), ("tr.sql", fires.as_str())]),
        ["tr.sql::set_updated_at -> fn.sql::set_updated_at"]
    );
    // In one file the trigger has an identity of its own.
    for source in [format!("{stated}{fires}"), format!("{fires}{stated}")] {
        assert_eq!(
            callees(&[("one.sql", source.as_str())]),
            ["one.sql::trigger.set_updated_at -> one.sql::set_updated_at"]
        );
    }
    // One trigger per table, all of one name, are not candidates either.
    let other = trigger("touch", "set_updated_at") + &trigger("set_updated_at", "touch_all");
    assert_eq!(
        callees(&[("fn.sql", function.as_str()), ("tr.sql", other.as_str())]),
        ["tr.sql::touch -> fn.sql::set_updated_at"]
    );
}

/// The grammar has no `CREATE PROCEDURE`, so recovery installs one, before or
/// after the trigger of its name.
#[test]
fn a_procedure_and_a_trigger_of_one_name_are_two_symbols_in_either_order() {
    let procedure = "CREATE PROCEDURE refresh_total(IN x INT) BEGIN UPDATE t SET n = x; END;\n";
    let other = "CREATE PROCEDURE other() BEGIN CALL refresh_total(1); END;\n";
    for body in [
        "CALL refresh_total(NEW.x);",
        "BEGIN CALL refresh_total(NEW.x); END;",
    ] {
        let fires = format!("CREATE TRIGGER refresh_total AFTER INSERT ON a FOR EACH ROW {body}\n");
        for source in [
            format!("{fires}{procedure}{other}"),
            format!("{procedure}{fires}{other}"),
            format!("{other}{fires}{procedure}"),
        ] {
            let extraction = extract_file("one.sql", &source);
            for (name, text) in [
                ("one.sql::trigger.refresh_total", "CREATE TRIGGER"),
                ("one.sql::refresh_total", "CREATE PROCEDURE"),
            ] {
                let symbol = extraction
                    .symbols
                    .iter()
                    .find(|symbol| symbol.qualified_name == name)
                    .unwrap_or_else(|| panic!("{name} in {source}"));
                assert!(
                    source[symbol.span.start_byte..].starts_with(text),
                    "{source}"
                );
            }
            assert_eq!(
                callees(&[("one.sql", source.as_str())]),
                [
                    "one.sql::other -> one.sql::refresh_total",
                    "one.sql::trigger.refresh_total -> one.sql::refresh_total"
                ],
                "{source}"
            );
        }
    }
}
