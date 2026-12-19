//! X48 — a receiver rooted at a host global **object** is the runtime's, not a
//! value whose type could not be inferred.
//!
//! `UnresolvedClass::UninferredReceiver` is documented as "a method call whose
//! receiver exists but could not be typed" — a structural limit of a
//! syntax-directed extractor, and the one class of miss no extractor work will
//! remove. `console.log(...)` is not that. `console` is a property of the
//! global object; its type is stated by the runtime, exactly as `std::fs`'s is
//! stated by Rust's extern prelude, which X43 already acted on.
//!
//! The distinction is not cosmetic. `net_permille` is
//! `resolved / (resolved + unresolved - explained)`, and `HostGlobal` is one of
//! the three explained classes while `UninferredReceiver` is not — so every
//! `JSON.stringify` sat in the denominator of the number this project ratchets,
//! permanently, with no work that could ever move it.
//!
//! Measured at 4cfec79: **126 of the 316** JavaScript `uninferred_receiver`
//! rows on this repository were rooted at one of these names, and 7,408 of
//! 58,904 across scholarlm's JS/TS.
//!
//! The table is never sufficient by itself, and the three guards are what these
//! tests are mostly about: a scope that binds the name, a corpus that declares
//! it, and a receiver that is an expression rather than a path all keep their
//! rows where they were.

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

/// The class of every unresolved row for `callee_name`.
fn classes_for(result: &ResolutionResult, name: &str) -> Vec<String> {
    result
        .unresolved
        .iter()
        .filter(|row| row.callee_name == name)
        .map(|row| row.class.label().to_string())
        .collect()
}

fn environment_for(result: &ResolutionResult, name: &str) -> Option<String> {
    result.unresolved.iter().find_map(|row| {
        (row.callee_name == name)
            .then(|| match &row.class {
                UnresolvedClass::HostGlobal { environment } => Some(environment.clone()),
                _ => None,
            })
            .flatten()
    })
}

const RUNTIME_USER: &str = "\
export function report(rows) {
  console.log(JSON.stringify(rows));
  const cwd = process.env.PWD;
  return Math.max(rows.length, 0) + cwd.length;
}
";

#[test]
fn a_member_of_a_runtime_object_is_explained_by_the_runtime() {
    let result = resolve(&[("report.js", RUNTIME_USER)]);

    for name in ["log", "stringify", "max"] {
        let classes = classes_for(&result, name);
        assert!(
            !classes.is_empty(),
            "{name} must still be recorded — the ledger covers every rung that ran"
        );
        assert!(
            classes.iter().all(|class| class == "host_global"),
            "{name} is a member of an object the runtime injects, not a value \
             whose type could not be inferred — got {classes:?}"
        );
    }
    assert_eq!(
        environment_for(&result, "log").as_deref(),
        Some("web+node"),
        "the environment is the evidence and travels with the classification"
    );
    assert_eq!(
        environment_for(&result, "stringify").as_deref(),
        Some("ecma")
    );
}

/// The abstention this rung is bounded by, asserted so it cannot be widened by
/// accident.
///
/// `process.env.PWD` reads a property of a property, and `process` is what the
/// runtime injected either way — so the *fact* is that this is the runtime's.
/// The rung still declines it, because X44 reduces a receiver structurally and
/// `JSON.stringify(rows)` as the receiver of `.padStart(…)` is recorded as
/// `JSON.stringify`: after that reduction a call result and a property read are
/// the same string, and claiming one would claim the other. Requiring the
/// receiver to *be* the root costs these rows and invents nothing, which is the
/// trade this ladder makes everywhere else.
#[test]
fn a_property_path_is_declined_because_a_reduced_receiver_cannot_prove_it() {
    let result = resolve(&[("report.js", RUNTIME_USER)]);

    let classes = classes_for(&result, "PWD");
    assert!(
        !classes.is_empty(),
        "`process.env.PWD` is still recorded — the ledger covers every rung that ran"
    );
    assert!(
        classes.iter().all(|class| class != "host_global"),
        "the rung must not claim a receiver it cannot tell from a call result — \
         got {classes:?}"
    );
}

/// The corpus veto, and the half that matters. A repository that declares its
/// own `Date` is a repository where `Date.parse` may well name that
/// declaration, and calling it "the runtime declares this" would hide exactly
/// the defect this tier exists to surface.
#[test]
fn a_runtime_name_the_corpus_declares_stays_a_defect() {
    const OWN_DATE: &str = "\
export class Date {
  static parse(text) {
    return text;
  }
}
";
    const USER: &str = "\
export function when(text) {
  return Date.parse(text);
}
";
    let result = resolve(&[("date.js", OWN_DATE), ("when.js", USER)]);

    let classes = classes_for(&result, "parse");
    assert!(
        classes.iter().all(|class| class != "host_global"),
        "this corpus declares its own `Date`; the runtime's is not the evidence \
         — got {classes:?}"
    );
}

/// The scope veto. `const process = spawn(...)` makes `process.kill()` a call
/// on a local value, and the runtime's `process` says nothing about it.
#[test]
fn a_scope_that_binds_the_name_keeps_the_receiver_local() {
    const SHADOWED: &str = "\
export function run(spawn) {
  const process = spawn('ls');
  return process.kill();
}
";
    let result = resolve(&[("run.js", SHADOWED)]);

    let classes = classes_for(&result, "kill");
    assert!(
        classes.iter().all(|class| class != "host_global"),
        "`process` here is what this function bound, not what the runtime \
         injected — got {classes:?}"
    );
}

/// The import veto, which needs no rung of its own: an import of the name
/// returns `External` several rungs earlier, and that is the stronger answer.
#[test]
fn an_imported_name_is_external_and_never_reaches_the_object_table() {
    const IMPORTED: &str = "\
import { performance } from 'perf_hooks';

export function tick() {
  return performance.now();
}
";
    let result = resolve(&[("tick.js", IMPORTED)]);

    let classes = classes_for(&result, "now");
    assert!(
        classes.iter().all(|class| class != "host_global"),
        "an import statement in this file is stronger evidence than any name \
         list — got {classes:?}"
    );
}

/// A **callee** that is one of these names is not a call the runtime can
/// answer: `console(...)` is an extraction defect and must keep the tier that
/// says so. The object table is asked only about receivers.
#[test]
fn the_object_table_never_answers_for_a_bare_callee() {
    const CALLED_AS_FUNCTION: &str = "\
export function odd() {
  return console('what');
}
";
    let result = resolve(&[("odd.js", CALLED_AS_FUNCTION)]);

    let classes = classes_for(&result, "console");
    assert!(
        classes.iter().all(|class| class != "host_global"),
        "a call whose callee is `console` cannot be a real call; classifying it \
         as expected would hide the extraction defect — got {classes:?}"
    );
}

/// A chained call whose text happens to start at a runtime object is an
/// expression, not a path. `JSON.stringify(rows).length` reads a property of a
/// *string*, and that string's type is what could not be inferred.
#[test]
fn a_chained_call_rooted_at_a_runtime_object_is_still_an_uninferred_receiver() {
    const CHAINED: &str = "\
export function size(rows) {
  return JSON.stringify(rows).padStart(4, '0');
}
";
    let result = resolve(&[("size.js", CHAINED)]);

    let classes = classes_for(&result, "padStart");
    assert!(
        classes.iter().all(|class| class != "host_global"),
        "the receiver of `padStart` is the string `stringify` returned, whose \
         type is exactly what this resolver cannot infer — got {classes:?}"
    );
}

/// No other language family has a global object for these names to live on. A
/// Python `math.floor(x)` is answered by the import rungs, and must not be
/// answered from a JavaScript table.
#[test]
fn the_object_table_is_javascript_only() {
    const PYTHON: &str = "\
import math


def area(radius):
    return math.floor(radius)
";
    let result = resolve(&[("area.py", PYTHON)]);

    let classes = classes_for(&result, "floor");
    assert!(
        classes.iter().all(|class| class != "host_global"),
        "`math` in Python is an import, and the import rungs own it — got \
         {classes:?}"
    );
}

/// Interface/class `Field` and `Method` symbols named `document`, `process`, or
/// `window` must NOT veto `HostGlobal` classification for runtime globals.
#[test]
fn field_and_method_members_do_not_veto_host_globals() {
    const MEMBERS: &str = "\
export interface ConflictSession {
  document: string;
  process: number;
  window: boolean;
}

export class SessionHolder {
  document: string = '';
  process() {
    return 1;
  }
  window() {
    return 2;
  }
}

export class LocalDom {
  querySelector(s: string) { return s; }
  exit(code: number) { return code; }
  addEventListener(ev: string) { return ev; }
}
";
    const CALLER: &str = "\
export function boot() {
  document.querySelector('#app');
  window.addEventListener('load');
  return process.exit(0);
}
";
    let result = resolve(&[("session.ts", MEMBERS), ("boot.ts", CALLER)]);

    for (name, expected_env) in [
        ("querySelector", "web"),
        ("addEventListener", "web"),
        ("exit", "node"),
    ] {
        let classes = classes_for(&result, name);
        assert!(
            !classes.is_empty(),
            "{name} must be recorded in unresolved ledger"
        );
        assert!(
            classes.iter().all(|class| class == "host_global"),
            "`Field`/`Method` members named `document`/`process`/`window` must not veto \
             host global `{name}` — got {classes:?}"
        );
        assert_eq!(
            environment_for(&result, name).as_deref(),
            Some(expected_env)
        );
    }
}

/// Top-level class, function, or variable declarations named `document`,
/// `process`, or `window` MUST still veto `HostGlobal`.
#[test]
fn top_level_declarations_still_veto_host_globals() {
    const SHADOW_DECLS: &str = "\
export class document {
  static querySelector(s: string) { return s; }
}
export function process() { return 0; }
export const window = { addEventListener: (_e: string) => {} };
";
    const CALLER: &str = "\
export function run() {
  document.querySelector('#x');
  process.exit(1);
  window.addEventListener('click');
}
";
    let result = resolve(&[("shadow.ts", SHADOW_DECLS), ("run.ts", CALLER)]);

    for name in ["querySelector", "exit", "addEventListener"] {
        let classes = classes_for(&result, name);
        assert!(
            classes.iter().all(|class| class != "host_global"),
            "top-level declaration must still veto host global `{name}` — got {classes:?}"
        );
    }
}

/// All seven added Web/Node globals (`AbortController`, `AbortSignal`,
/// `Buffer`, `TextDecoder`, `TextEncoder`, `URL`, `URLSearchParams`) classify
/// as `host_global` with their respective environments.
#[test]
fn expanded_web_and_node_host_global_objects_classify_cleanly() {
    const NAMESAKES: &str = "\
export class Local {
  abort() {}
  timeout(ms: number) { return ms; }
  from(s: string) { return s; }
  decode(b: unknown) { return b; }
  encode(s: string) { return s; }
  createObjectURL(x: unknown) { return x; }
  toString() { return ''; }
}
";
    const CALLER: &str = "\
export function useGlobals(x: unknown) {
  AbortController.abort();
  AbortSignal.timeout(100);
  Buffer.from('hi');
  TextDecoder.decode(x);
  TextEncoder.encode('hi');
  URL.createObjectURL(x);
  URLSearchParams.toString();
}
";
    let result = resolve(&[("local.ts", NAMESAKES), ("globals.ts", CALLER)]);

    for (name, expected_env) in [
        ("abort", "web+node"),
        ("timeout", "web+node"),
        ("from", "node"),
        ("decode", "web+node"),
        ("encode", "web+node"),
        ("createObjectURL", "web+node"),
        ("toString", "web+node"),
    ] {
        let classes = classes_for(&result, name);
        assert!(
            !classes.is_empty(),
            "{name} must be recorded in unresolved ledger"
        );
        assert!(
            classes.iter().all(|class| class == "host_global"),
            "expanded host global member `{name}` should be `host_global` — got {classes:?}"
        );
        assert_eq!(
            environment_for(&result, name).as_deref(),
            Some(expected_env)
        );
    }
}

/// JS/TS string-literal receivers classify as `builtin` strictly by receiver
/// literal syntax, never by `callee_name`. Local methods sharing DOM/stdlib
/// names on untyped receivers must remain `uninferred_receiver`.
#[test]
fn jsts_string_literal_receivers_are_builtin_without_callee_name_heuristics() {
    const NAMESAKES: &str = "\
export class Custom {
  repeat(n: number) { return n; }
  split(sep: string) { return [sep]; }
  trim() { return ''; }
  replace(a: string, b: string) { return a + b; }
  get(k: string) { return k; }
  send(msg: string) { return msg; }
  close() {}
}
";
    const CALLER: &str = "\
export function literals(name: string, obj: any) {
  const a = \"x\".repeat(4);
  const b = 'a,b'.split(',');
  const c = `hello ${name}`.trim();
  const d = \"say \\\"hi\\\"\".replace('hi', 'bye');
  const e = \"0123456789012345678901234567890123456789012345678901234567890123456789\".trim();
  const chained = \"x\".repeat(2).trim();
  const cmp = (\"a\" === \"b\").toString();
  obj.get('k');
  obj.send('m');
  obj.close();
  obj.repeat(3);
  return [a, b, c, d, e, chained, cmp];
}
";
    let result = resolve(&[("custom.ts", NAMESAKES), ("literals.ts", CALLER)]);

    let class_of = |receiver_prefix: &str, callee: &str| -> Vec<String> {
        result
            .unresolved
            .iter()
            .filter(|row| {
                row.callee_name == callee
                    && row
                        .receiver
                        .as_deref()
                        .is_some_and(|r| r.starts_with(receiver_prefix))
            })
            .map(|row| row.class.label().to_string())
            .collect()
    };

    // Pure string-literal receivers (double-quoted, single-quoted, template,
    // escaped quotes, and >64-char truncated literal) are `builtin`.
    let repeat_classes = class_of("\"x\"", "repeat");
    assert!(
        !repeat_classes.is_empty() && repeat_classes.iter().all(|c| c == "builtin"),
        "\"x\".repeat(...) must be builtin — got {repeat_classes:?}"
    );
    assert_eq!(class_of("'a,b'", "split"), vec!["builtin"]);
    assert_eq!(class_of("`hello ${name}`", "trim"), vec!["builtin"]);
    assert_eq!(class_of("\"say \\\"hi\\\"\"", "replace"), vec!["builtin"]);
    assert_eq!(class_of("\"0123456789", "trim"), vec!["builtin"]);

    // Chained call on a string literal (`"x".repeat(2).trim()`) and binary
    // expression (`("a" === "b").toString()`) are NOT pure string literals.
    let chained = class_of("\"x\".repeat", "trim");
    assert!(
        !chained.is_empty() && chained.iter().all(|c| c != "builtin"),
        "chained call on string literal must not be classified as builtin — got {chained:?}"
    );
    let cmp = class_of("\"a\" === \"b\"", "toString");
    assert!(
        !cmp.is_empty() && cmp.iter().all(|c| c != "builtin"),
        "comparison expression starting with string literal must not be builtin — got {cmp:?}"
    );

    // Local methods sharing DOM/stdlib `callee_name` values on untyped `obj`
    // must NEVER be misclassified as `builtin` or `host_global`.
    for name in ["get", "send", "close", "repeat"] {
        let obj_classes = class_of("obj", name);
        assert!(
            !obj_classes.is_empty()
                && obj_classes
                    .iter()
                    .all(|c| c == "uninferred_receiver"),
            "untyped receiver `obj.{name}()` must remain `uninferred_receiver` — got {obj_classes:?}"
        );
    }
}
