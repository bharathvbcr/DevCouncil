//! What a module-level declaration holds is looked up, not scanned for.
//!
//! `Resolver::index_extractions` asks of every module-level declaration which
//! symbols and names its span holds and which references are assigned to it.
//! Each question used to read the whole file, so a file of `n` declarations
//! cost `n * n`: 5 s for 10,000 aliases in a debug build.

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::Resolver;
use std::time::{Duration, Instant};

fn aliases(count: usize) -> Vec<Extraction> {
    let mut source = String::from("import { core } from './core';\nconst a0 = core;\n");
    for i in 1..count {
        source.push_str(&format!("const a{i} = a{};\n", i - 1));
    }
    vec![
        extract_file(
            "src/core.ts",
            "export const core = {\n  info(): void {},\n};\n",
        ),
        extract_file("src/user.ts", &source),
    ]
}

fn factories(count: usize) -> Vec<Extraction> {
    let mut source = String::from("function make() { return 1; }\n");
    for i in 0..count {
        source.push_str(&format!("const a{i} = make();\n"));
    }
    vec![extract_file("src/user.ts", &source)]
}

/// The least of three timings of indexing alone, so a pause of the machine
/// does not decide the ratio.
fn index_time(extractions: &[Extraction]) -> Duration {
    (0..3)
        .map(|_| {
            let mut resolver = Resolver::new();
            let start = Instant::now();
            resolver.index_extractions(extractions);
            start.elapsed()
        })
        .min()
        .expect("three timings")
}

/// Eight times the declarations is eight times the work when each is looked
/// up and up to sixty-four times when each scans the file (about fifty measured). The
/// assertion is on the ratio, so it says the same thing on any machine.
fn assert_near_linear(what: &str, corpus: fn(usize) -> Vec<Extraction>) {
    let small = index_time(&corpus(1_250));
    let large = index_time(&corpus(10_000));
    let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-9);
    assert!(
        ratio < 24.0,
        "8x the {what} took {ratio:.1}x the time to index ({small:?} -> {large:?})"
    );
}

#[test]
fn indexing_a_chain_of_module_aliases_is_near_linear() {
    assert_near_linear("aliases", aliases);
}

#[test]
fn indexing_many_module_values_built_by_a_call_is_near_linear() {
    assert_near_linear("factory values", factories);
}
