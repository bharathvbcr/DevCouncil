//! Shared store abstraction for store-backed audit commands (`diff_check`,
//! `breaking_check`, `routes`, `api_impact`, `shape_check`).
//!
//! Routing every audit entry point through [`AuditSource`] removes manual
//! `Option<&StackedStore>` branching from protocol dispatchers so stacked
//! worktree overlays, structured honesty envelopes, and worktree freshness
//! are enforced by construction without adding extra SQLite or git probes
//! on standalone [`Store`]s.

use std::path::PathBuf;

use anyhow::Result;
use devmap_analyze::model::AnalysisDisclosure;
use devmap_store::Store;

use crate::cancel::Cancel;
use crate::engine::{graph_core_for_stacked_cancellable, graph_core_for_store_cancellable};
use crate::honesty::HonestyEnvelope;
use crate::model::SourceFreshness;
use crate::stacked::StackedStore;

/// Store handle passed into store-backed audit commands.
///
/// Standalone repositories use [`AuditSource::Plain`]; stacked worktree lanes
/// use [`AuditSource::Stacked`] so every audit reads the merged base + delta
/// overlay and stamps worktree-aware freshness and honesty metadata.
#[derive(Clone, Copy)]
pub enum AuditSource<'a> {
    Plain(&'a Store),
    Stacked(&'a StackedStore),
}

impl<'a> AuditSource<'a> {
    /// Construct an [`AuditSource`] from a base store and an optional stacked
    /// worktree overlay.
    pub fn from_parts(store: &'a Store, stacked: Option<&'a StackedStore>) -> Self {
        match stacked {
            Some(stacked) => Self::Stacked(stacked),
            None => Self::Plain(store),
        }
    }

    /// The underlying persisted [`Store`] (the store itself in plain mode, or
    /// the immutable base snapshot in stacked mode).
    pub fn base_store(self) -> &'a Store {
        match self {
            Self::Plain(store) => store,
            Self::Stacked(stacked) => stacked.base_store(),
        }
    }

    /// The active [`StackedStore`], if this source is stacked.
    pub fn stacked(self) -> Option<&'a StackedStore> {
        match self {
            Self::Plain(_) => None,
            Self::Stacked(stacked) => Some(stacked),
        }
    }

    /// Whether this source reads through a stacked worktree overlay.
    pub fn is_stacked(self) -> bool {
        matches!(self, Self::Stacked(_))
    }

    /// Latest persisted generation ID in the underlying store, or `None` when
    /// unbuilt.
    pub fn latest_generation_id(self) -> Result<Option<u32>> {
        Ok(self.base_store().latest_generation_id()?)
    }

    /// Repository root recorded by the store (plain) or worktree root
    /// (stacked).
    pub fn repo_root(self) -> Result<Option<PathBuf>> {
        match self {
            Self::Plain(store) => Ok(store.latest_repo_root()?.map(PathBuf::from)),
            Self::Stacked(stacked) => Ok(Some(stacked.worktree_root().to_path_buf())),
        }
    }

    /// Source freshness disclosure for this audit source.
    ///
    /// On [`AuditSource::Plain`] this delegates directly to
    /// `store.query_source_freshness()` with no extra git or SQLite probes; on
    /// [`AuditSource::Stacked`] it returns the stacked worktree's delta
    /// freshness without probing a donor store.
    pub fn source_freshness(self) -> SourceFreshness {
        match self {
            Self::Plain(store) => SourceFreshness::from_store(store.query_source_freshness()),
            Self::Stacked(stacked) => stacked.delta_source_freshness(),
        }
    }

    /// Construct a [`HonestyEnvelope`] initialized with this source's
    /// freshness verdict.
    pub fn honesty_envelope(self) -> HonestyEnvelope {
        match self {
            Self::Plain(store) => HonestyEnvelope::from_store(store),
            Self::Stacked(stacked) => HonestyEnvelope::from_stacked(stacked),
        }
    }

    /// Materialize the merged code-graph core JSON value, checking `cancel`
    /// cooperatively.
    pub fn graph_core_cancellable(self, cancel: &Cancel) -> Result<serde_json::Value> {
        match self {
            Self::Plain(store) => graph_core_for_store_cancellable(store, cancel),
            Self::Stacked(stacked) => graph_core_for_stacked_cancellable(stacked, cancel),
        }
    }

    /// Read the corpus-level [`AnalysisDisclosure`] for this source (merged
    /// over the stacked overlay when dirty).
    pub fn analysis_disclosure(self, cancel: &Cancel) -> Option<AnalysisDisclosure> {
        match self {
            Self::Plain(store) => store.latest_analysis_disclosure().ok().flatten(),
            Self::Stacked(stacked) => stacked.merged_analysis_disclosure(cancel).ok().flatten(),
        }
    }

    /// Reason why the indexed graph lags behind the working tree on a stacked
    /// lane (unsynced worktree edits), or `None` on standalone stores or synced
    /// lanes.
    pub fn unsynced_gap_reason(self) -> Option<String> {
        match self {
            Self::Plain(_) => None,
            Self::Stacked(stacked) => match stacked.unsynced_paths() {
                Ok(paths) if paths.is_empty() => None,
                Ok(paths) => Some(format!(
                    "{} edited file(s) are not in the stacked delta yet",
                    paths.len()
                )),
                Err(err) => Some(format!(
                    "cannot tell whether the stacked delta is current ({err})"
                )),
            },
        }
    }
}
