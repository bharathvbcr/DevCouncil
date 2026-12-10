//! Integration tests for `devmap-lsplabel` using a deterministic mock LSP
//! locator so every language registry entry, call-edge labeling path, and
//! liveness labeling path is verified in CI without external servers.

use std::collections::BTreeMap;

use devmap_resolve::lsp::{LineIndex, LspAnswer, LspLocation, LspQuery};
use lsplabel::registry::{find_oracle_server, ORACLE_SERVERS};
use lsplabel::run::{label_language, symbol_hash, OracleLimits};
use rustlabel::run::{LocateFailure, Locator};

struct MockLocator {
    definitions: BTreeMap<(String, u32, u32), LspAnswer>,
    references: BTreeMap<(String, u32, u32), LspAnswer>,
}

impl Locator for MockLocator {
    fn locate(
        &mut self,
        query: LspQuery,
        file: &str,
        _source: &str,
        line: u32,
        character: u32,
    ) -> Result<LspAnswer, LocateFailure> {
        let key = (file.to_string(), line, character);
        let map = match query {
            LspQuery::References => &self.references,
            _ => &self.definitions,
        };
        Ok(map.get(&key).cloned().unwrap_or_default())
    }
}

#[test]
fn oracle_registry_covers_at_least_15_languages_and_matches_language_specs() {
    assert!(
        ORACLE_SERVERS.len() >= 15,
        "expected >= 15 oracle languages, got {}",
        ORACLE_SERVERS.len()
    );
    for spec in ORACLE_SERVERS {
        let lang_spec = spec.language_spec().unwrap_or_else(|| {
            panic!(
                "oracle language {} (lsp_id={}) has no matching LANGUAGE_SPECS entry",
                spec.language, spec.lsp_id
            )
        });
        assert_eq!(lang_spec.lsp_id, spec.lsp_id);
        assert!(
            !spec.pinned_version.is_empty(),
            "{} needs a pinned version",
            spec.language
        );
        assert_eq!(find_oracle_server(spec.language), Some(spec));
    }
}

#[test]
fn lsplabel_produces_call_edge_and_liveness_labels_from_lsp_answers() {
    let source = "\
package demo

func helper() int {
    return 42
}

func deadHelper() int {
    return 7
}

func main() {
    _ = helper()
}
";
    let files = vec![("main.go".to_string(), source.to_string())];
    let index = LineIndex::new(source);
    let helper_def_byte = source.find("helper() int").unwrap();
    let (helper_def_line, helper_def_col) = index.position(source, helper_def_byte);
    let helper_call_byte = source.find("helper()\n").unwrap();
    let (helper_call_line, helper_call_col) = index.position(source, helper_call_byte);

    let mut definitions = BTreeMap::new();
    definitions.insert(
        ("main.go".to_string(), helper_call_line, helper_call_col),
        LspAnswer {
            locations: vec![LspLocation {
                file: "main.go".to_string(),
                line: helper_def_line,
                character: helper_def_col,
            }],
            ..Default::default()
        },
    );

    let mut locator = MockLocator {
        definitions,
        references: BTreeMap::new(),
    };
    let outcome = label_language(
        "go",
        "gopls",
        "0.18.1",
        &files,
        &mut locator,
        &OracleLimits::default(),
    );

    assert!(
        outcome.report.balances(),
        "report must balance: {:?}",
        outcome.report
    );
    assert_eq!(outcome.labels.recall.len(), 1);
    assert_eq!(outcome.labels.recall[0].language, "go");
    assert_eq!(outcome.labels.recall[0].caller, "main.go::main");
    assert_eq!(outcome.labels.recall[0].truth, "main.go::helper");
    assert_eq!(outcome.labels.oracle.len(), 1);
    assert_eq!(outcome.labels.oracle[0].uses.len(), 1);
    assert!(
        outcome
            .labels
            .dead
            .iter()
            .any(|d| d.id == "main.go::deadHelper" && d.truly_dead),
        "expected deadHelper to be labelled truly_dead, got {:?}",
        outcome.labels.dead
    );
    for d in &outcome.labels.dead {
        assert_eq!(d.symbol_hash, symbol_hash(&d.id));
        assert!(d.symbol_hash.starts_with("h:") && d.symbol_hash.len() == 14);
    }
}
