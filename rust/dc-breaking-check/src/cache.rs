//! What identifies a cached breaking-check verdict.

use std::collections::BTreeMap;
use std::path::Path;

use devmap_query::overlay::WorktreeOverlay;
use devmap_query::stat_memo::stat_key;
use serde::{Deserialize, Serialize};

use crate::extract::content_sha256;
use crate::model::{BreakingCheckOptions, BreakingCheckReport, MAX_TRANSITIVE_DEPTH};

/// Version of the rules that turn a range into a verdict. Bump it whenever the
/// same range over the same index can be judged differently, or a verdict
/// cached under the old rules keeps being served.
const VERDICT_RULES: u32 = 1;

/// A row of the range cache.
#[derive(Serialize, Deserialize)]
pub(crate) struct CachedVerdict {
    /// [`worktree_state`] from before the route scan, which is the only part of
    /// the check that reads the worktree. `None` when there was no route to scan
    /// for: such a verdict holds in every worktree.
    pub(crate) scanned: Option<String>,
    pub(crate) report: BreakingCheckReport,
}

/// The range cache's last key column: everything besides the two commits, the
/// generation number and the worktree that decides a verdict.
///
/// The options are in it because a report computed without routes, or with a
/// higher confidence floor, has fewer findings than the caller asking for them
/// must see. The indexed files are in it, by path and content, because one
/// shared cache serves many stores whose generation numbers each start at 1, and
/// an index built from a dirty worktree carries the commit of a clean one. A
/// stacked lane's delta is in it, by path and content, because the lane answers
/// from it and its base alone does not.
pub(crate) fn range_variant(
    indexed: &BTreeMap<String, u64>,
    delta: Option<&WorktreeOverlay>,
    mode: &str,
    opts: &BreakingCheckOptions,
) -> String {
    let indexed: Vec<String> = indexed
        .iter()
        .map(|(path, hash)| format!("{hash:016x} {path}"))
        .collect();
    let delta = delta.map_or_else(|| "none".to_string(), delta_state);
    format!(
        "{mode};rules={VERDICT_RULES};confidence={};depth={};routes={};index={};delta={delta}",
        opts.min_confidence,
        opts.max_transitive_depth.clamp(1, MAX_TRANSITIVE_DEPTH),
        opts.include_routes,
        content_sha256(&indexed.join("\n")),
    )
}

/// The files a lane's delta replaces, adds or deletes, by path and content.
fn delta_state(overlay: &WorktreeOverlay) -> String {
    let modified = overlay.modified_files.iter();
    let deleted = overlay.tombstoned_files.iter();
    let mut files: Vec<String> = modified
        .map(|(path, hash)| format!("{hash} {}", path.display()))
        .chain(deleted.map(|path| format!("deleted {}", path.display())))
        .collect();
    files.sort();
    content_sha256(&files.join("\n"))
}

/// The indexed files as they are on disk, by size and time stamps. They are the
/// files the route scan reads, and none is opened here. Git is not asked: it
/// does not name an edited file in a nested repository or an ignored one.
pub(crate) fn worktree_state(
    root: &Path,
    indexed: &BTreeMap<String, u64>,
    delta: Option<&WorktreeOverlay>,
) -> String {
    let added = delta
        .into_iter()
        .flat_map(|overlay| overlay.modified_files.keys());
    let mut files: Vec<String> = indexed
        .keys()
        .map(Path::new)
        .chain(added.map(|path| path.as_path()))
        .map(|path| {
            let stat = std::fs::symlink_metadata(root.join(path));
            let state = stat.map_or_else(|err| err.kind().to_string(), |meta| stat_key(&meta));
            format!("{state} {}", path.display())
        })
        .collect();
    files.sort();
    content_sha256(&files.join("\n"))
}
