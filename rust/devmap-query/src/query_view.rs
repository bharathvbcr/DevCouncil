//! Unified read interface over plain [`Store`] and stacked [`StackedStore`]
//! overlays.
//!
//! Diagnostic modules accept `&dyn QueryView` rather than raw `&Store` so
//! current-generation reads automatically route through the stacked worktree
//! overlay when present, while explicit historical-generation reads remain
//! available for generation-over-generation diffs.

use std::sync::Arc;

use devmap_analyze::{CloneCandidate, SymbolSizeRecord};
use devmap_extract::model::{Extraction, InlineSuppression, WiringKind};
use devmap_store::{
    DeadFilter, DeadPage, GenerationEdges, InlineSuppressionRead, Store, StoredEdge,
};

use crate::cancel::{Cancel, QueryCancelled};
use crate::model::SourceFreshness;
use crate::stacked::StackedStore;

/// Internal read contract implemented by both [`Store`] (plain mode) and
/// [`StackedStore`] (stacked worktree overlay mode).
pub(crate) trait QueryView {
    /// Latest persisted generation ID, or `None` when no generation exists.
    fn latest_generation_id(&self) -> anyhow::Result<Option<u32>>;

    /// Repository root for current-generation path resolution and local config
    /// lookup. Returns the worktree root for [`StackedStore`].
    fn latest_repo_root(&self) -> anyhow::Result<Option<String>>;

    /// Source freshness disclosure for the active view (delta-aware when a
    /// stacked lane has uncommitted changes).
    fn source_freshness(&self) -> SourceFreshness;

    /// Current-generation extractions, merged with the stacked overlay when
    /// dirty, abandoning between rows if `cancel` is tripped.
    fn latest_extractions_cancellable(&self, cancel: &Cancel) -> anyhow::Result<Vec<Extraction>>;

    /// Current-generation edge index alongside its generation ID, merged with
    /// the stacked overlay when dirty. Avoids cloning `GenerationEdges` on
    /// clean lanes.
    fn generation_edges_with_id(
        &self,
        cancel: &Cancel,
    ) -> anyhow::Result<Option<(u32, Arc<GenerationEdges>)>>;

    /// Dead-symbol page (including dead clusters, unreachable files, and
    /// unwired candidates), filtered by `filter` when provided.
    fn dead_page_filtered(
        &self,
        limit: usize,
        filter: Option<&DeadFilter>,
        cancel: &Cancel,
    ) -> anyhow::Result<Option<DeadPage>>;

    /// Clone candidates and unsigned symbol count for the current view.
    fn latest_clone_candidates(&self) -> anyhow::Result<(Vec<CloneCandidate>, usize)>;

    /// Symbol size records and unrecognized-kind count for the current view.
    fn latest_symbol_sizes(&self) -> anyhow::Result<(Vec<SymbolSizeRecord>, usize)>;

    /// Explicit historical-generation IDs retained in the underlying store,
    /// newest first.
    fn retained_generation_ids(&self) -> anyhow::Result<Vec<u32>>;

    /// Explicit historical-generation edges valid at `generation_id` meeting
    /// `min_confidence`. Returns `Ok(None)` if `generation_id` is not retained.
    fn edges_for_generation(
        &self,
        generation_id: u32,
        min_confidence: f32,
    ) -> anyhow::Result<Option<Vec<StoredEdge>>>;

    /// The inline suppression directives the view holds for `generation`, the
    /// generation the caller read its findings from: those of the files in
    /// `paths`, or of every file with `None`.
    ///
    /// `Ok(None)` when that generation is no longer in the store, so the
    /// caller cannot pair its findings with another generation's waivers.
    /// Under a dirty stacked overlay a file the worktree changed answers with
    /// the directives of its worktree text, and a file it deleted with none:
    /// the findings a stacked query returns are about the worktree, and a
    /// directive added or removed there has to count.
    fn inline_suppressions(
        &self,
        generation: u32,
        paths: Option<&[String]>,
        cancel: &Cancel,
    ) -> anyhow::Result<Option<Vec<InlineSuppression>>>;

    /// The persisted store behind the view: the store itself in plain mode,
    /// the base store under a stacked overlay. Generation-keyed reads the
    /// overlay does not carry (package manifests, stored architecture) go here.
    fn persisted_store(&self) -> &Store;

    /// Whether the view reflects the persisted store cleanly with no dirty
    /// worktree overlay deltas.
    fn is_clean_persisted(&self) -> bool;
}

impl QueryView for Store {
    fn latest_generation_id(&self) -> anyhow::Result<Option<u32>> {
        Ok(self.latest_generation_id()?)
    }

    fn latest_repo_root(&self) -> anyhow::Result<Option<String>> {
        Ok(self.latest_repo_root()?)
    }

    fn source_freshness(&self) -> SourceFreshness {
        SourceFreshness::from_store(self.query_source_freshness())
    }

    fn latest_extractions_cancellable(&self, cancel: &Cancel) -> anyhow::Result<Vec<Extraction>> {
        self.latest_extractions_until(&mut || cancel.check().is_err())?
            .ok_or_else(|| anyhow::Error::new(QueryCancelled))
    }

    fn generation_edges_with_id(
        &self,
        cancel: &Cancel,
    ) -> anyhow::Result<Option<(u32, Arc<GenerationEdges>)>> {
        cancel.check()?;
        Ok(self.generation_edges_with_id()?)
    }

    fn dead_page_filtered(
        &self,
        limit: usize,
        filter: Option<&DeadFilter>,
        cancel: &Cancel,
    ) -> anyhow::Result<Option<DeadPage>> {
        cancel.check()?;
        Ok(self.dead_page_filtered(limit, filter)?)
    }

    fn latest_clone_candidates(&self) -> anyhow::Result<(Vec<CloneCandidate>, usize)> {
        Ok(self.latest_clone_candidates()?)
    }

    fn latest_symbol_sizes(&self) -> anyhow::Result<(Vec<SymbolSizeRecord>, usize)> {
        Ok(self.latest_symbol_sizes()?)
    }

    fn retained_generation_ids(&self) -> anyhow::Result<Vec<u32>> {
        Ok(self.retained_generation_ids()?)
    }

    fn edges_for_generation(
        &self,
        generation_id: u32,
        min_confidence: f32,
    ) -> anyhow::Result<Option<Vec<StoredEdge>>> {
        Ok(self.edges_for_generation(generation_id, min_confidence)?)
    }

    fn inline_suppressions(
        &self,
        generation: u32,
        paths: Option<&[String]>,
        cancel: &Cancel,
    ) -> anyhow::Result<Option<Vec<InlineSuppression>>> {
        stored_inline_suppressions(self, generation, paths, cancel)
    }

    fn persisted_store(&self) -> &Store {
        self
    }

    fn is_clean_persisted(&self) -> bool {
        true
    }
}

impl QueryView for StackedStore {
    fn latest_generation_id(&self) -> anyhow::Result<Option<u32>> {
        Ok(self.base_store().latest_generation_id()?)
    }

    fn latest_repo_root(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(self.worktree_root().to_string_lossy().into_owned()))
    }

    fn source_freshness(&self) -> SourceFreshness {
        if self.has_delta_changes() {
            self.delta_source_freshness()
        } else {
            SourceFreshness::from_store(self.base_store().query_source_freshness())
        }
    }

    fn latest_extractions_cancellable(&self, cancel: &Cancel) -> anyhow::Result<Vec<Extraction>> {
        self.merged_extractions_cancellable(cancel)
    }

    fn generation_edges_with_id(
        &self,
        cancel: &Cancel,
    ) -> anyhow::Result<Option<(u32, Arc<GenerationEdges>)>> {
        self.generation_edges_with_id(cancel)
    }

    fn dead_page_filtered(
        &self,
        limit: usize,
        filter: Option<&DeadFilter>,
        cancel: &Cancel,
    ) -> anyhow::Result<Option<DeadPage>> {
        self.dead_page_filtered(limit, filter, cancel)
    }

    fn latest_clone_candidates(&self) -> anyhow::Result<(Vec<CloneCandidate>, usize)> {
        self.latest_clone_candidates()
    }

    fn latest_symbol_sizes(&self) -> anyhow::Result<(Vec<SymbolSizeRecord>, usize)> {
        self.latest_symbol_sizes()
    }

    fn retained_generation_ids(&self) -> anyhow::Result<Vec<u32>> {
        Ok(self.base_store().retained_generation_ids()?)
    }

    fn edges_for_generation(
        &self,
        generation_id: u32,
        min_confidence: f32,
    ) -> anyhow::Result<Option<Vec<StoredEdge>>> {
        Ok(self
            .base_store()
            .edges_for_generation(generation_id, min_confidence)?)
    }

    fn inline_suppressions(
        &self,
        generation: u32,
        paths: Option<&[String]>,
        cancel: &Cancel,
    ) -> anyhow::Result<Option<Vec<InlineSuppression>>> {
        if !self.has_delta_changes() {
            return stored_inline_suppressions(self.base_store(), generation, paths, cancel);
        }
        let overlay = self.overlay();
        // What the worktree says about a file it changed, or `None` for a
        // file the base still speaks for.
        let worktree_answer = |path: &str| -> Option<Vec<InlineSuppression>> {
            let as_path = std::path::Path::new(path);
            if overlay.is_file_tombstoned(as_path) {
                return Some(Vec::new());
            }
            match overlay.added_extractions.get(path) {
                Some(extraction) => Some(extraction_inline_suppressions(extraction)),
                None => overlay.modified_files.contains_key(as_path).then(Vec::new),
            }
        };
        match paths {
            Some(paths) => {
                let mut found = Vec::new();
                let mut from_base = Vec::new();
                for path in paths {
                    match worktree_answer(path) {
                        Some(suppressions) => found.extend(suppressions),
                        None => from_base.push(path.clone()),
                    }
                }
                let Some(base) = stored_inline_suppressions(
                    self.base_store(),
                    generation,
                    Some(&from_base),
                    cancel,
                )?
                else {
                    return Ok(None);
                };
                found.extend(base);
                Ok(Some(found))
            }
            None => {
                let Some(base) =
                    stored_inline_suppressions(self.base_store(), generation, None, cancel)?
                else {
                    return Ok(None);
                };
                let mut found: Vec<InlineSuppression> = base
                    .into_iter()
                    .filter(|suppression| worktree_answer(&suppression.file_path).is_none())
                    .collect();
                let mut changed: Vec<&String> = overlay.added_extractions.keys().collect();
                changed.sort();
                for path in changed {
                    cancel.check()?;
                    found.extend(worktree_answer(path).unwrap_or_default());
                }
                Ok(Some(found))
            }
        }
    }

    fn persisted_store(&self) -> &Store {
        self.base_store()
    }

    fn is_clean_persisted(&self) -> bool {
        !self.has_delta_changes()
    }
}

/// The directives one extraction carries.
fn extraction_inline_suppressions(extraction: &Extraction) -> Vec<InlineSuppression> {
    extraction
        .wiring
        .iter()
        .filter(|annotation| annotation.kind == WiringKind::Suppress)
        .filter_map(|annotation| {
            InlineSuppression::from_wiring_annotation(&extraction.file_path, annotation)
        })
        .collect()
}

/// [`Store::inline_suppressions_for_generation`] as the view reports it: a
/// cancelled read is the query's cancellation, a missing generation is `None`.
fn stored_inline_suppressions(
    store: &Store,
    generation: u32,
    paths: Option<&[String]>,
    cancel: &Cancel,
) -> anyhow::Result<Option<Vec<InlineSuppression>>> {
    match store
        .inline_suppressions_for_generation(generation, paths, &mut || cancel.check().is_err())?
    {
        InlineSuppressionRead::Read(found) => Ok(Some(found)),
        InlineSuppressionRead::GenerationGone => Ok(None),
        InlineSuppressionRead::Stopped => Err(anyhow::Error::new(QueryCancelled)),
    }
}
