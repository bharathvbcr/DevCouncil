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

use std::collections::HashSet;
use std::mem::{size_of, size_of_val};
use std::sync::Arc;

use devmap_resolve::resolver::ResolutionStateSnapshot;
use devmap_resolve::{Resolution, ResolvedEdge, UnresolvedReference};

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
            edges_by_file,
            seam_edges,
            unresolved_by_file,
            file_index_deps,
            seam_state,
            usage: _,
            incoming_sources_by_target,
            edge_bucket_bytes,
            seam_edges_bytes: _,
            unresolved_bucket_bytes,
            index_deps_bucket_bytes,
            total_edge_bucket_bytes: _,
            total_unresolved_bucket_bytes: _,
            total_index_deps_bucket_bytes: _,
        } = snapshot;
        let edges_by_file_bytes = edges_by_file.iter().fold(
            crate::heap_size::grown_block(
                edges_by_file
                    .len()
                    .saturating_mul(size_of::<(String, Vec<ResolvedEdge>)>()),
            ),
            |sum, (file, bucket)| total([sum, block(file.len()), self.edges(bucket)]),
        );
        let unresolved_by_file_bytes = unresolved_by_file.iter().fold(
            crate::heap_size::grown_block(unresolved_by_file.len().saturating_mul(size_of::<(
                String,
                Vec<UnresolvedReference>,
            )>(
            ))),
            |sum, (file, bucket)| total([sum, block(file.len()), self.unresolved(bucket)]),
        );
        total([
            edges_by_file_bytes,
            self.edges(seam_edges),
            unresolved_by_file_bytes,
            heap_bytes(file_index_deps),
            heap_bytes(seam_state),
            heap_bytes(incoming_sources_by_target),
            heap_bytes(edge_bucket_bytes),
            heap_bytes(unresolved_bucket_bytes),
            heap_bytes(index_deps_bucket_bytes),
        ])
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
    use std::collections::BTreeMap;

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

    fn snapshot(resolutions: &[Arc<Resolution>]) -> ResolutionStateSnapshot {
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
        ResolutionStateSnapshot::from_full_resolve(
            &[],
            resolutions.iter().map(edge).collect(),
            Vec::new(),
            BTreeMap::new(),
            Default::default(),
        )
    }

    fn measured(resolutions: &[Arc<Resolution>]) -> usize {
        ResolutionMeter::default().state_snapshot(&snapshot(resolutions))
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
    fn two_states_share_one_meter() {
        let one = ambiguous(&list());
        let alone = measured(&[Arc::clone(&one)]);
        let mut meter = ResolutionMeter::default();
        meter.state_snapshot(&snapshot(&[Arc::clone(&one)]));
        let after = meter.state_snapshot(&snapshot(&[one]));
        assert!(after > 0 && after < alone / 2, "{alone} to {after}");
    }

    #[test]
    fn a_state_counts_what_each_file_read_of_the_index() {
        let one = ambiguous(&list());
        let bare = snapshot(&[Arc::clone(&one)]);
        let mut with_deps = snapshot(&[one]);
        with_deps.file_index_deps = BTreeMap::from([("a.py".to_string(), vec![1, 2, 3, 4])]);
        let bare = ResolutionMeter::default().state_snapshot(&bare);
        let with_deps = ResolutionMeter::default().state_snapshot(&with_deps);
        assert!(with_deps > bare, "{bare} to {with_deps}");
    }

    #[test]
    fn state_snapshot_deduplicates_shared_candidate_lists_and_counts_index_deps() {
        let shared = list();
        let one_list = ResolutionMeter::default().candidates(&shared);
        let one = ambiguous(&shared);
        let mut both = snapshot(&[Arc::clone(&one), ambiguous(&shared)]);
        both.file_index_deps = BTreeMap::from([("a.py".to_string(), vec![1, 2, 3, 4])]);
        let single = measured(&[one]);
        let both = ResolutionMeter::default().state_snapshot(&both);
        assert!(both > single, "second edge + file_index_deps counted");
        assert!(
            both < single + one_list / 2,
            "shared Arc candidate list must not be double-counted: {single} vs {both}"
        );
    }
}
