//! tslabel on the committed TypeScript accuracy fixture, held equal to
//! `rust/testdata/accuracy/ts.labels.json`, on a small non-ASCII checkout
//! whose positions must line up byte for byte, and on one that holds the
//! destructuring, type-query and receiver rules. All three need node and the pinned
//! compiler (`npm ci --prefix rust/tools/tslabel/shim`), so they are
//! `#[ignore]`d: a default run reports them as not run, never as passed. Asked
//! to run (`-- --ignored`) without them, they fail; an ignored test that was
//! requested and could not execute must not pass.
//!
//! `TSLABEL_UPDATE=1` rewrites the committed file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use tslabel::shim::{check_prerequisites, label_checkout, ShimConfig};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/accuracy/ts")
}

fn golden() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/accuracy/ts.labels.json")
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tslabel-golden-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Every path under `dir` with its size and modification time: what the
/// labeller must leave as it found it.
fn listing(dir: &Path) -> BTreeMap<PathBuf, (u64, SystemTime)> {
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, (u64, SystemTime)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            out.insert(entry.path(), (meta.len(), meta.modified().unwrap()));
            if meta.is_dir() {
                walk(&entry.path(), out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, &mut out);
    out
}

fn prerequisites(dir: &Path, config: &ShimConfig) {
    if let Err(missing) = check_prerequisites(config) {
        let _ = std::fs::remove_dir_all(dir);
        panic!("NOT RUN: {missing}. The golden test was asked to run and could not, which is not a pass.");
    }
}

#[test]
#[ignore = "needs node and the pinned typescript: npm ci --prefix rust/tools/tslabel/shim && cargo test -p devmap-tslabel --test it golden -- --ignored"]
fn the_fixture_labels_match_the_committed_file() {
    let dir = scratch("fixture");
    copy(&fixture(), &dir);
    let config = ShimConfig::for_tests();
    prerequisites(&dir, &config);
    let before = listing(&dir);
    let outcome = label_checkout(&dir, &config).unwrap_or_else(|e| panic!("{e}"));
    let after = listing(&dir);
    let (sources, _) =
        devmap_extract::collect_sources_with_report(&dir.canonicalize().unwrap()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    eprintln!("tslabel golden report: {:#?}", outcome.report);
    assert_eq!(before, after, "the labeller wrote into the checkout");

    // Every call DevMap's extractor reads is attributed to the caller the
    // labeller names for the same site: a recall row from any other caller
    // would read as a miss for a naming reason.
    let mut matched = 0;
    let mut disagree = Vec::new();
    for (path, source) in sources
        .iter()
        .filter(|(p, _)| tslabel::run::is_typescript_family(p))
    {
        for call in devmap_extract::extract_file(path, source).calls {
            let name = call
                .callee_name
                .rsplit(['.', ':'])
                .next()
                .unwrap_or_default();
            let Some(site) = outcome
                .site_callers
                .iter()
                .filter(|s| {
                    &s.file == path
                        && s.name == name
                        && (call.span.start_byte..call.span.end_byte).contains(&s.at)
                })
                .min_by_key(|s| s.at)
            else {
                continue;
            };
            matched += 1;
            let recorded = call.caller_symbol.clone().unwrap_or_else(|| path.clone());
            if site.caller != recorded {
                disagree.push(format!(
                    "{path}@{} {name}: DevMap {recorded}, labeller {}",
                    site.at, site.caller
                ));
            }
        }
    }
    assert!(
        matched > 100,
        "only {matched} extracted calls matched a site"
    );
    assert!(
        disagree.is_empty(),
        "{} of {matched} calls disagree:\n{}",
        disagree.len(),
        disagree.join("\n")
    );
    // A call row's `site` is the byte range DevMap's extractor stores for the
    // same call (`ExtractedCall.span`), so site recall can match it exactly.
    let spans: std::collections::BTreeSet<String> = sources
        .iter()
        .filter(|(p, _)| tslabel::run::is_typescript_family(p))
        .flat_map(|(path, source)| {
            devmap_extract::extract_file(path, source)
                .calls
                .into_iter()
                .map(move |c| format!("{path}:{}-{}", c.span.start_byte, c.span.end_byte))
        })
        .collect();
    let off_span: Vec<String> = outcome
        .labels
        .recall
        .iter()
        .filter(|l| l.construct != "value")
        .filter(|l| !l.site.as_ref().is_some_and(|s| spans.contains(s)))
        .map(|l| format!("{} {} {:?}", l.construct, l.name, l.site))
        .collect();
    let call_rows = outcome
        .labels
        .recall
        .iter()
        .filter(|l| l.construct != "value")
        .count();
    assert!(call_rows > 90, "only {call_rows} call rows");
    assert!(
        off_span.is_empty(),
        "{} of {call_rows} call sites are no extracted call's span:\n{}",
        off_span.len(),
        off_span.join("\n")
    );
    let r = &outcome.report;
    assert!(r.cut_short().is_empty(), "{:?}", r.cut_short());
    assert!(r.balances(), "{r:?}");
    assert_eq!(r.files_with_syntax_errors, 0);
    // The fixture's one unresolved import is its C26 row: `../lib/CaseFile`
    // names `casefile.ts` in the wrong case. It must not resolve on any disk,
    // or the labels would differ between macOS and Linux.
    assert_eq!(
        r.unresolved_relative_sample,
        vec!["apps/web/src/components/PaperList.tsx: ../lib/CaseFile".to_string()],
    );
    assert_eq!(r.unknown.get("unresolved_import"), Some(&1), "{r:?}");
    assert!(r.labelled > 0 && r.covered_callers > 0, "{r:?}");
    let got = outcome.labels.encode().unwrap();
    if std::env::var_os("TSLABEL_UPDATE").is_some() {
        std::fs::write(golden(), &got).unwrap();
        return;
    }
    let want = std::fs::read(golden()).unwrap_or_else(|e| panic!("{}: {e}", golden().display()));
    assert!(
        got == want,
        "{} is not the labeller's output; regenerate with TSLABEL_UPDATE=1 cargo test -p devmap-tslabel --test it golden -- --ignored (and re-run the scorer test in devmap-analyze)",
        golden().display()
    );
}

/// The checker counts UTF-16 units and DevMap counts bytes: a call after
/// two-, three- and four-byte characters (and a BOM) must still name the
/// function it is written in and the one it calls.
#[test]
#[ignore = "needs node and the pinned typescript: npm ci --prefix rust/tools/tslabel/shim && cargo test -p devmap-tslabel --test it golden -- --ignored"]
fn positions_after_non_ascii_text_name_the_right_symbols() {
    let dir = scratch("utf8");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("wide.ts"),
        "\u{feff}// é — 日本 — 😀\nexport function größe(): string { return '😀😀'; }\nexport function rufer(): string { const s = 'ü日😀'; return s + größe(); }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("use.ts"),
        "import { größe } from './wide';\n/* 😀 */ export function nutzer(): string { return größe(); }\n",
    )
    .unwrap();
    let config = ShimConfig::for_tests();
    prerequisites(&dir, &config);
    let outcome = label_checkout(&dir, &config).unwrap_or_else(|e| panic!("{e}"));
    let _ = std::fs::remove_dir_all(&dir);
    eprintln!("{:#?}", outcome.report);
    let rows: Vec<(String, String)> = outcome
        .labels
        .recall
        .iter()
        .map(|r| (r.caller.clone(), r.truth.clone()))
        .collect();
    assert_eq!(
        rows,
        vec![
            ("use.ts::nutzer".to_string(), "wide.ts::größe".to_string()),
            ("wide.ts::rufer".to_string(), "wide.ts::größe".to_string()),
        ],
        "{:?}",
        outcome.report
    );
    // A site is the call's byte range, BOM included, as golabel's and DevMap's
    // are: `größe()` is 9 bytes (7 UTF-16 units), at 87 in `use.ts` and 154 in
    // `wide.ts`.
    let sites: Vec<Option<&str>> = outcome
        .labels
        .recall
        .iter()
        .map(|r| r.site.as_deref())
        .collect();
    assert_eq!(sites, vec![Some("use.ts:87-96"), Some("wide.ts:154-163")]);
    assert!(
        outcome.report.unknown.is_empty(),
        "{:?}",
        outcome.report.unknown
    );
}

#[test]
#[ignore = "needs node and the pinned typescript: npm ci --prefix rust/tools/tslabel/shim && cargo test -p devmap-tslabel --test it golden -- --ignored"]
fn destructured_imports_type_queries_and_assigned_receivers_are_uses() {
    let dir = scratch("uses");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("mod.ts"),
        "export function helper(): number { return 1; }\n// Namesakes of the external names below, so their sites are asked.\nexport function rerender(): void {}\nexport function getDoc(): void {}\nexport function makeDeps() { return { helper }; }\n",
    )
    .unwrap();
    // `const { helper } = await import(...)` is the module's function; a
    // destructured parameter, or a `const` destructured from one, is not followed
    // (its value is the caller's).
    std::fs::write(
        dir.join("dyn.ts"),
        "export async function viaImport(): Promise<number> {\n  const { helper } = await import('./mod');\n  return helper();\n}\nexport function withDefault({ run }: { run: () => number }): number { return run(); }\nimport type { makeDeps } from './mod';\nexport function viaParam(deps: ReturnType<typeof makeDeps>): number { const { helper } = deps; return helper(); }\nexport async function renamed(): Promise<number> { const { helper: h } = await import('./mod'); return h(); }\n",
    )
    .unwrap();
    // `typeof helper` in a signature is a use with no recall row.
    std::fs::write(
        dir.join("types.ts"),
        "import { helper } from './mod';\nexport function shaped(x: ReturnType<typeof helper>): number { return x; }\n",
    )
    .unwrap();
    // Destructuring a value from a package the checkout does not hold is
    // external, not unknown, so the caller stays covered.
    std::fs::write(
        dir.join("ext.ts"),
        "import { render } from 'uninstalled-lib';\nexport async function useExt(): Promise<void> {\n  const { rerender } = render();\n  rerender();\n  const { getDoc } = await import('uninstalled-db');\n  getDoc();\n}\n",
    )
    .unwrap();
    // `Badge.displayName = ...` reads `Badge`.
    std::fs::write(
        dir.join("card.ts"),
        "export function Badge(): string { return 'b'; }\n(Badge as unknown as { displayName: string }).displayName = 'Badge';\nexport function named(): void { Badge.call(null); }\n",
    )
    .unwrap();
    let config = ShimConfig::for_tests();
    prerequisites(&dir, &config);
    let outcome = label_checkout(&dir, &config).unwrap_or_else(|e| panic!("{e}"));
    let _ = std::fs::remove_dir_all(&dir);
    eprintln!("{:#?}", outcome.report);
    let rows: Vec<(String, String, String)> = outcome
        .labels
        .recall
        .iter()
        .map(|r| (r.construct.clone(), r.caller.clone(), r.truth.clone()))
        .collect();
    let row = |c: &str, from: &str, to: &str| (c.to_string(), from.to_string(), to.to_string());
    assert!(
        rows.contains(&row("bare", "dyn.ts::viaImport", "mod.ts::helper")),
        "{rows:?}"
    );
    // A renamed destructuring key (`{ helper: h }`) names the property it
    // reads, not a value use of it: the call through `h` is the use.
    assert!(
        rows.contains(&row("bare", "dyn.ts::renamed", "mod.ts::helper")),
        "{rows:?}"
    );
    assert!(
        !rows.contains(&row("value", "dyn.ts::renamed", "mod.ts::helper")),
        "{rows:?}"
    );
    assert!(
        rows.contains(&row("value", "card.ts", "card.ts::Badge")),
        "{rows:?}"
    );
    assert!(
        rows.contains(&row("value", "card.ts::named", "card.ts::Badge")),
        "{rows:?}"
    );
    assert!(
        !rows.iter().any(|r| r.1.starts_with("types.ts")
            || r.1 == "dyn.ts::withDefault"
            || r.1 == "dyn.ts::viaParam"),
        "{rows:?}"
    );
    let oracle = &outcome.labels.oracle[0];
    assert!(
        oracle
            .uses
            .iter()
            .any(|u| u.caller == "types.ts::shaped" && u.callee == "mod.ts::helper"),
        "{:?}",
        oracle.uses
    );
    assert!(
        ["dyn.ts::withDefault", "dyn.ts::viaParam", "ext.ts::useExt"]
            .iter()
            .all(|w| oracle.covered_callers.iter().any(|c| c == w)),
        "{:?}",
        oracle.covered_callers
    );
    assert!(
        outcome.report.unknown.is_empty(),
        "{:?}",
        outcome.report.unknown
    );
}
