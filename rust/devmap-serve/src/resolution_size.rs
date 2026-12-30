//! How many bytes of heap the resolver's rows hold, each shared part once.
//!
//! [`crate::heap_size`] reads sizes off `Serialize`, which writes an `Arc` as
//! the value in it. The rows share theirs: every call of a name that many files
//! declare points at one list of candidates. Walked like that, the list was
//! counted again for each call, and the state of a small workspace with common
//! names measured several times the memory it held and was thrown away.
//!
//! The patterns name every field and variant, so one added later does not
//! compile until it is counted here.

#[cfg(test)]
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::mem::{size_of, size_of_val};
use std::sync::Arc;

use devmap_resolve::resolver::ResolutionStateSnapshot;
#[cfg(test)]
use devmap_resolve::resolver::ReusedFileResolution;
#[cfg(test)]
use devmap_resolve::ResolutionResult;
use devmap_resolve::{Resolution, ResolvedEdge, UnresolvedReference};

#[cfg(test)]
use crate::heap_size::grown_block;
use crate::heap_size::{block, heap_bytes};

/// The strong and weak counts an `Arc` keeps in front of its value.
const ARC_COUNTS: usize = 2 * size_of::<usize>();

/// Counts rows and remembers the shared allocations already counted. One meter
/// has to count everything that may share with each other, and all of it has to
/// stay alive meanwhile: an allocation is known by its address.
#[derive(Default)]
pub struct ResolutionMeter {
    seen: HashSet<*const ()>,
}

impl ResolutionMeter {
    /// Heap bytes of a [`ResolutionStateSnapshot`] that this meter has not
    /// counted yet.
    pub fn state_snapshot(&mut self, snapshot: &ResolutionStateSnapshot) -> usize {
        let ResolutionStateSnapshot {
            edges,
            unresolved,
            file_index_deps,
            seam_state,
            usage: _,
        } = snapshot;
        total([
            self.edges(edges),
            self.unresolved(unresolved),
            heap_bytes(file_index_deps),
            heap_bytes(seam_state),
        ])
    }

    /// Heap bytes of `result` that this meter has not counted yet.
    #[cfg(test)]
    pub fn result(&mut self, result: &ResolutionResult) -> usize {
        let ResolutionResult {
            edges,
            receiver_types,
            reexport_chains,
            unresolved,
        } = result;
        total([
            self.edges(edges),
            heap_bytes(receiver_types),
            heap_bytes(reexport_chains),
            self.unresolved(unresolved),
        ])
    }

    /// Heap bytes of `files` that this meter has not counted yet.
    #[cfg(test)]
    pub fn reused_files(&mut self, files: &BTreeMap<String, ReusedFileResolution>) -> usize {
        let entry = size_of::<(String, ReusedFileResolution)>();
        let entries = grown_block(files.len().saturating_mul(entry));
        files.iter().fold(entries, |sum, (path, file)| {
            let ReusedFileResolution {
                content_hash: _,
                edges,
                unresolved,
                package_groups,
                index_deps,
            } = file;
            total([
                sum,
                block(path.len()),
                self.edges(edges),
                self.unresolved(unresolved),
                heap_bytes(package_groups),
                heap_bytes(index_deps),
            ])
        })
    }

    fn edges(&mut self, edges: &Vec<ResolvedEdge>) -> usize {
        edges.iter().fold(rows_block(edges), |sum, edge| {
            let ResolvedEdge {
                source_file,
                target_file,
                source_symbol,
                target_symbol,
                edge_kind: _,
                confidence: _,
                resolution,
                evidence: _,
                details,
                access_mode: _,
            } = edge;
            total([
                sum,
                block(source_file.len()),
                block(target_file.len()),
                block(source_symbol.len()),
                block(target_symbol.len()),
                resolution.as_ref().map_or(0, |r| self.resolution(r)),
                details.as_ref().map_or(0, |text| block(text.len())),
            ])
        })
    }

    fn unresolved(&mut self, rows: &Vec<UnresolvedReference>) -> usize {
        rows.iter().fold(rows_block(rows), |sum, row| {
            let UnresolvedReference {
                source_file,
                source_symbol,
                callee_name,
                kind: _,
                resolution,
                class,
                receiver,
                site: _,
            } = row;
            total([
                sum,
                block(source_file.len()),
                block(source_symbol.len()),
                block(callee_name.len()),
                self.resolution(resolution),
                heap_bytes(class),
                receiver.as_ref().map_or(0, |text| block(text.len())),
            ])
        })
    }

    fn resolution(&mut self, resolution: &Arc<Resolution>) -> usize {
        if !self.first_sight(resolution) {
            return 0;
        }
        let own = block(ARC_COUNTS + size_of::<Resolution>());
        // Two resolutions can be separate and still share their candidates.
        let held = match &**resolution {
            Resolution::AmbiguousGlobal {
                candidates,
                family: _,
            } => self.candidates(candidates),
            Resolution::CappedGlobal {
                candidates,
                total: _,
                limit,
                family: _,
            } => {
                let limit_bytes = if self.first_sight(limit) {
                    block(ARC_COUNTS + limit.len())
                } else {
                    0
                };
                limit_bytes.saturating_add(self.candidates(candidates))
            }
            Resolution::LanguageServerDispatch {
                candidates,
                server: first,
                server_version: second,
            }
            | Resolution::ScipDispatch {
                candidates,
                indexer: first,
                indexer_version: second,
            }
            | Resolution::Dispatch {
                candidates,
                via_file: first,
                via_symbol: second,
            } => total([
                self.candidates(candidates),
                block(first.len()),
                block(second.len()),
            ]),
            // Nothing in these is shared.
            whole @ (Resolution::SameFile { .. }
            | Resolution::SamePackage { .. }
            | Resolution::ImportScoped { .. }
            | Resolution::ReceiverType { .. }
            | Resolution::LanguageServer { .. }
            | Resolution::UniqueGlobal { .. }
            | Resolution::Unresolved { .. }
            | Resolution::Structural { .. }
            | Resolution::UniqueNamespaced { .. }
            | Resolution::Scip { .. }) => heap_bytes(whole),
        };
        own.saturating_add(held)
    }

    fn candidates(&mut self, candidates: &Arc<[(String, String)]>) -> usize {
        if !self.first_sight(candidates) {
            return 0;
        }
        let rows = block(ARC_COUNTS.saturating_add(size_of_val(&**candidates)));
        candidates.iter().fold(rows, |sum, (file, symbol)| {
            total([sum, block(file.len()), block(symbol.len())])
        })
    }

    fn first_sight<T: ?Sized>(&mut self, shared: &Arc<T>) -> bool {
        self.seen.insert(Arc::as_ptr(shared).cast())
    }
}

/// The block a list keeps its rows in, unused places included.
fn rows_block<T>(rows: &Vec<T>) -> usize {
    block(rows.capacity().saturating_mul(size_of::<T>()))
}

fn total<const N: usize>(parts: [usize; N]) -> usize {
    parts.into_iter().fold(0, usize::saturating_add)
}

#[cfg(test)]
mod tests {
    use super::*;
    use devmap_extract::model::EdgeKind;
    use devmap_resolve::model::LangFamily;

    fn list() -> Arc<[(String, String)]> {
        (0..200)
            .map(|at| (format!("src/file_{at}.py"), "weigh".to_string()))
            .collect()
    }

    fn ambiguous(candidates: &Arc<[(String, String)]>) -> Arc<Resolution> {
        Arc::new(Resolution::AmbiguousGlobal {
            candidates: Arc::clone(candidates),
            family: LangFamily::Python,
        })
    }

    fn result(resolutions: &[Arc<Resolution>]) -> ResolutionResult {
        let edge = |resolution: &Arc<Resolution>| {
            ResolvedEdge::resolved(
                "a.py".into(),
                "b.py".into(),
                "a".into(),
                "b".into(),
                EdgeKind::Calls,
                Arc::clone(resolution),
                None,
            )
        };
        ResolutionResult {
            edges: resolutions.iter().map(edge).collect(),
            receiver_types: BTreeMap::new(),
            reexport_chains: BTreeMap::new(),
            unresolved: Vec::new(),
        }
    }

    fn measured(resolutions: &[Arc<Resolution>]) -> usize {
        ResolutionMeter::default().result(&result(resolutions))
    }

    #[test]
    fn a_shared_list_is_counted_once_and_separate_ones_each() {
        let shared = list();
        let one_list = ResolutionMeter::default().candidates(&shared);
        assert!(one_list > 200 * size_of::<(String, String)>());

        let one = ambiguous(&shared);
        let single = measured(&[Arc::clone(&one)]);
        // The same resolution twice, and two that share only their list.
        for pair in [
            [Arc::clone(&one), Arc::clone(&one)],
            [Arc::clone(&one), ambiguous(&shared)],
        ] {
            let both = measured(&pair);
            assert!(both > single, "the second row itself is counted");
            assert!(both < single + one_list / 2, "{single} to {both}");
        }
        let separate = measured(&[one, ambiguous(&list())]);
        assert!(separate >= single + one_list, "{single} to {separate}");
    }

    #[test]
    fn files_and_the_whole_result_share_one_meter() {
        let one = ambiguous(&list());
        let whole = result(&[Arc::clone(&one)]);
        let file = ReusedFileResolution {
            content_hash: 1,
            edges: result(&[one]).edges,
            unresolved: Vec::new(),
            package_groups: BTreeMap::new(),
            index_deps: Vec::new(),
        };
        let files = BTreeMap::from([("a.py".to_string(), file)]);
        let alone = ResolutionMeter::default().reused_files(&files);
        let mut meter = ResolutionMeter::default();
        meter.result(&whole);
        let after = meter.reused_files(&files);
        assert!(after > 0 && after < alone / 2, "{alone} to {after}");
    }

    #[test]
    fn state_snapshot_deduplicates_shared_candidate_lists_and_counts_index_deps() {
        let shared = list();
        let one_list = ResolutionMeter::default().candidates(&shared);
        let one = ambiguous(&shared);
        let two = ambiguous(&shared);
        let snapshot = ResolutionStateSnapshot {
            edges: result(&[Arc::clone(&one), two]).edges,
            unresolved: Vec::new(),
            file_index_deps: BTreeMap::from([("a.py".to_string(), vec![1, 2, 3, 4])]),
            seam_state: Default::default(),
            usage: Default::default(),
        };
        let single = ResolutionStateSnapshot {
            edges: result(&[one]).edges,
            unresolved: Vec::new(),
            file_index_deps: BTreeMap::new(),
            seam_state: Default::default(),
            usage: Default::default(),
        };
        let m_single = ResolutionMeter::default().state_snapshot(&single);
        let m_both = ResolutionMeter::default().state_snapshot(&snapshot);
        assert!(m_both > m_single, "second edge + file_index_deps counted");
        assert!(
            m_both < m_single + one_list / 2,
            "shared Arc candidate list must not be double-counted: {m_single} vs {m_both}"
        );
    }
}
