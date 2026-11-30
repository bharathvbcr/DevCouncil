//! A name a destructured parameter binds is the parameter, not a function of
//! the same name elsewhere.
//!
//! scholarlm's CI scripts inject their side effects through defaulted
//! destructured parameters — `function probe({ run = spawnSync } = {})` — and
//! call `run(...)`. DevMap bound every such call to the one exported `run` in
//! the corpus, `scripts/python-bootstrap.js::run`, at UniqueGlobal confidence:
//! six of the corpus's seven UniqueGlobal edges, all wrong.

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::Resolver;

fn edges(files: &[(&str, &str)]) -> Vec<(String, String)> {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolution");
    resolution
        .edges
        .iter()
        .map(|e| (e.source_symbol.clone(), e.target_symbol.clone()))
        .collect()
}

const GLOBALS: &str = "\
export function run(cmd) { return cmd; }
export function pollFn() { return 1; }
";

#[test]
fn a_defaulted_destructured_parameter_shadows_a_global_of_its_name() {
    let probe = "\
import { spawnSync } from 'node:child_process';
export function probe({ platform = process.platform, run = spawnSync } = {}) {
  return run('cc', [platform]);
}
export function nested({ run = spawnSync } = {}) {
  const ask = (args) => run('xcrun', args);
  return ask(['--show-sdk-path']);
}
export function plain({ pollFn }) { return pollFn(); }
export function renamed({ poll: pollFn = () => 0 }) { return pollFn(); }
export const arrow = ({ run } = {}) => run('x');
";
    let got = edges(&[
        ("scripts/globals.js", GLOBALS),
        ("scripts/probe.mjs", probe),
    ]);
    for caller in [
        "scripts/probe.mjs::probe",
        "scripts/probe.mjs::nested",
        "scripts/probe.mjs::plain",
        "scripts/probe.mjs::renamed",
        "scripts/probe.mjs::arrow",
    ] {
        assert!(
            !got.iter()
                .any(|(s, t)| s.starts_with(caller) && t.starts_with("scripts/globals.js::")),
            "{caller} bound a parameter to a global: {got:?}"
        );
    }
}

#[test]
fn a_function_that_does_not_bind_the_name_still_reaches_the_global() {
    let caller = "\
import { run } from './globals.js';
export function go({ platform = 'x' } = {}) { return run(platform); }
";
    let got = edges(&[("scripts/globals.js", GLOBALS), ("scripts/go.mjs", caller)]);
    assert!(
        got.iter()
            .any(|(s, t)| s == "scripts/go.mjs::go" && t == "scripts/globals.js::run"),
        "{got:?}"
    );
}
