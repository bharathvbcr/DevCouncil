//! In-process affected-test selection via `StoreQueryEngine::affected_tests_with_cursor`.

use anyhow::Result;
use devmap_query::{Budget, StoreQueryEngine};
use devmap_store::Store;
use serde::{Deserialize, Serialize};

/// Result of querying affected tests for a speculative batch diff.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AffectedTestSelection {
    /// Selected test file paths returned by `affected_tests_with_cursor`.
    pub test_paths: Vec<String>,
    /// Whether the DevMap store was available and queried.
    pub store_queried: bool,
    /// Optional note when store was absent or resolution was unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Compute affected tests for `changed_files` using
/// [`StoreQueryEngine::affected_tests_with_cursor`] in-process.
pub fn select_affected_tests(
    store: Option<&Store>,
    changed_files: &[String],
) -> Result<AffectedTestSelection> {
    if changed_files.is_empty() {
        return Ok(AffectedTestSelection {
            test_paths: Vec::new(),
            store_queried: store.is_some(),
            note: Some("no changed files in speculative batch diff".to_string()),
        });
    }

    let Some(store) = store else {
        return Ok(AffectedTestSelection {
            test_paths: Vec::new(),
            store_queried: false,
            note: Some(
                "no devmap store available; running configured test command without graph filtering"
                    .to_string(),
            ),
        });
    };

    let engine = StoreQueryEngine::new(store);
    let report =
        engine.affected_tests_with_cursor(changed_files, Budget::AFFECTED, 0.0, 3, None)?;

    let mut paths: Vec<String> = report
        .tests
        .items
        .into_iter()
        .map(|item| item.path)
        .collect();
    paths.sort();
    paths.dedup();

    Ok(AffectedTestSelection {
        test_paths: paths,
        store_queried: true,
        note: None,
    })
}
