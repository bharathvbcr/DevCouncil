//! A caller that caps resolution with `ThreadPool::install` must have the whole
//! streamed resolve run on that pool.
//!
//! One test per binary on purpose: the probe is whether rayon's global pool was
//! ever started in this process.

use std::collections::BTreeMap;

use devmap_extract::extract_file;
use devmap_resolve::resolver::{ChunkFileOutput, ResolutionChunkSink, SeamIndexState};
use devmap_resolve::{ResolutionLimits, Resolver};

#[derive(Default)]
struct Order(Vec<String>);

impl ResolutionChunkSink for Order {
    fn reset_for_retry(&mut self) -> Result<(), String> {
        self.0.clear();
        Ok(())
    }

    fn accept_chunk(&mut self, chunk: Vec<ChunkFileOutput<'_>>) -> Result<(), String> {
        self.0
            .extend(chunk.into_iter().map(|file| file.file_path.to_string()));
        Ok(())
    }
}

#[test]
fn overlapped_chunk_loading_does_not_start_the_global_pool() {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .expect("2-thread pool");
    pool.install(|| {
        let exts: Vec<_> = (0..6)
            .map(|i| {
                extract_file(
                    &format!("src/f{i}.ts"),
                    &format!("export function f{i}() {{ return f0(); }}\n"),
                )
            })
            .collect();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&exts);
        let mut seam_state = SeamIndexState::default();
        for ext in &exts {
            seam_state.insert_file(ext);
        }
        let mut sink = Order::default();
        resolver
            .resolve_all_streaming_from_chunks_with_limits_reusing(
                exts.len(),
                &seam_state,
                ResolutionLimits::default(),
                &BTreeMap::new(),
                2,
                |start, count| Ok(exts[start..(start + count).min(exts.len())].to_vec()),
                &mut sink,
            )
            .expect("streamed resolve");
        assert_eq!(sink.0.len(), exts.len());
    });
    // `build_global` only succeeds if nothing has started the global pool.
    assert!(
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build_global()
            .is_ok(),
        "resolution ran work on the global pool instead of the installed one"
    );
}
