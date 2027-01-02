//! Parity, determinism, snapshot round-trip, delta update, and interner
//! memory-footprint tests for the compacted `Resolver` index tables.

use devmap_extract::model::Extraction;
use devmap_extract::{extract_file, ProjectManifests};
use devmap_resolve::resolver::DeltaIndexOutcome;
use devmap_resolve::Resolver;

fn multi_lang_corpus() -> Vec<Extraction> {
    [
        (
            "src/lib.rs",
            r#"
pub mod engine;
use engine::Engine;

pub struct Host {
    engine: Engine,
}

impl Host {
    pub fn build(text: &str) -> u32 {
        let engine = Engine::new();
        let made = engine::make(text);
        let again = made.next().fresh();
        engine.go() + again.go()
    }

    pub fn run(&self) -> u32 {
        self.engine.go()
    }
}
"#,
        ),
        (
            "src/engine.rs",
            r#"
pub struct Engine;

impl Engine {
    pub fn new() -> Self {
        Engine
    }
    pub fn go(&self) -> u32 {
        1
    }
    pub fn next(&self) -> Engine {
        Engine
    }
    pub fn fresh(&self) -> Engine {
        Engine::new()
    }
}

pub fn make(_text: &str) -> Engine {
    Engine::new()
}
"#,
        ),
        (
            "web/service.ts",
            r#"
import { Client } from './client';

export class Service {
    private client: Client;
    constructor() {
        this.client = new Client();
    }
    execute(): string {
        const local = new Client();
        return this.client.fetch() + local.fetch();
    }
}
"#,
        ),
        (
            "web/client.ts",
            r#"
export class Client {
    fetch(): string {
        return "ok";
    }
}
"#,
        ),
        (
            "py/worker.py",
            r#"
from py.store import Store

class Worker:
    def __init__(self):
        self.store = Store()

    def process(self):
        local_store = Store()
        return self.store.read() + local_store.read()
"#,
        ),
        (
            "py/store.py",
            r#"
class Store:
    def read(self):
        return 1
"#,
        ),
        (
            "go/app.go",
            r#"package app

type Runner struct {
    helper *Helper
}

func (r *Runner) Start() int {
    h := NewHelper()
    return r.helper.Run() + h.Run()
}
"#,
        ),
        (
            "go/helper.go",
            r#"package app

type Helper struct{}

func NewHelper() *Helper { return &Helper{} }
func (h *Helper) Run() int { return 42 }
"#,
        ),
    ]
    .into_iter()
    .map(|(path, src)| extract_file(path, src))
    .collect()
}

fn canonical_resolution_json(resolver: &Resolver, corpus: &[Extraction]) -> String {
    let result = resolver.resolve_all(corpus).expect("resolve corpus");
    serde_json::to_string(&result).expect("serialize ResolutionResult")
}

#[test]
fn snapshot_roundtrip_and_magic_version_parity() {
    let manifests = ProjectManifests::default();
    let corpus = multi_lang_corpus();

    let mut cold = Resolver::new();
    cold.index_project_manifests(&manifests);
    cold.index_extractions(&corpus);
    let cold_json = canonical_resolution_json(&cold, &corpus);

    let mut bytes = cold.to_snapshot_bytes().expect("serialize DMRSLV08");
    assert_eq!(&bytes[..8], b"DMRSLV08", "snapshot magic must be DMRSLV08");

    let restored = Resolver::from_snapshot_bytes(&bytes, &manifests).expect("deserialize DMRSLV08");
    let restored_json = canonical_resolution_json(&restored, &corpus);
    assert_eq!(
        cold_json, restored_json,
        "resolution output after DMRSLV08 round-trip must match cold index"
    );

    // Prior format DMRSLV07 must be cleanly rejected.
    bytes[..8].copy_from_slice(b"DMRSLV07");
    assert!(
        Resolver::from_snapshot_bytes(&bytes, &manifests).is_err(),
        "DMRSLV07 snapshot must be rejected"
    );
}

#[test]
fn extraction_order_independence() {
    let manifests = ProjectManifests::default();
    let forward = multi_lang_corpus();
    let mut reversed = forward.clone();
    reversed.reverse();

    let mut r_fwd = Resolver::new();
    r_fwd.index_project_manifests(&manifests);
    r_fwd.index_extractions(&forward);

    let mut r_rev = Resolver::new();
    r_rev.index_project_manifests(&manifests);
    r_rev.index_extractions(&reversed);

    assert_eq!(
        canonical_resolution_json(&r_fwd, &forward),
        canonical_resolution_json(&r_rev, &forward),
        "interned ID assignment order must not affect resolution output"
    );
    let rev_snap = r_rev.to_snapshot_bytes().expect("rev snapshot");
    let r_rev_restored =
        Resolver::from_snapshot_bytes(&rev_snap, &manifests).expect("restore rev snapshot");
    assert_eq!(
        canonical_resolution_json(&r_fwd, &forward),
        canonical_resolution_json(&r_rev_restored, &forward),
        "restored snapshot from reversed extraction order must resolve identically"
    );
}

#[test]
fn delta_update_matches_cold_index_after_snapshot_restore() {
    let manifests = ProjectManifests::default();
    let initial = multi_lang_corpus();

    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&initial);
    let snap = resolver.to_snapshot_bytes().expect("snapshot");
    let mut delta_resolver =
        Resolver::from_snapshot_bytes(&snap, &manifests).expect("restore snapshot");

    // Edit the body of `web/service.ts` (same exported surface, changed receiver/call sites).
    let edited_service = extract_file(
        "web/service.ts",
        r#"
import { Client } from './client';

export class Service {
    private client: Client;
    constructor() {
        this.client = new Client();
    }
    execute(): string {
        const another = new Client();
        return another.fetch() + this.client.fetch();
    }
}
"#,
    );
    let prior_service = initial
        .iter()
        .find(|e| e.file_path == "web/service.ts")
        .cloned()
        .expect("prior web/service.ts");

    let mut updated_corpus = initial.clone();
    for ext in &mut updated_corpus {
        if ext.file_path == "web/service.ts" {
            *ext = edited_service.clone();
        }
    }

    let outcome = delta_resolver.update_extractions_delta(
        std::slice::from_ref(&edited_service),
        std::slice::from_ref(&prior_service),
        &[],
    );
    assert!(
        matches!(outcome, DeltaIndexOutcome::Applied { .. }),
        "expected delta update to apply cleanly, got {outcome:?}"
    );

    let mut cold_updated = Resolver::new();
    cold_updated.index_project_manifests(&manifests);
    cold_updated.index_extractions(&updated_corpus);

    assert_eq!(
        canonical_resolution_json(&delta_resolver, &updated_corpus),
        canonical_resolution_json(&cold_updated, &updated_corpus),
        "delta-updated interned resolver must match cold index resolution"
    );
}

#[test]
fn interner_deduplicates_paths_and_repeated_symbols_compactly() {
    let file_count = 60usize;
    let mut corpus = Vec::with_capacity(file_count);
    for i in 0..file_count {
        let path = format!("packages/service_{i:02}/src/handler.ts");
        let src = format!(
            r#"
export class SharedService {{
    private client: SharedClient;
    constructor() {{
        this.client = new SharedClient();
    }}
    handleRequest(): number {{
        const helper = new SharedClient();
        const a = this.client.executeQuery();
        const b = helper.executeQuery();
        return a + b + {i};
    }}
}}
export class SharedClient {{
    executeQuery(): number {{
        return {i};
    }}
}}
"#
        );
        corpus.push(extract_file(&path, &src));
    }

    let mut resolver = Resolver::new();
    resolver.index_extractions(&corpus);

    let (unique_paths, unique_strings, arena_heap_bytes) = resolver.interner_stats();
    // Each file has a unique path (`packages/service_XX/src/handler.ts`) and a
    // unique parent directory (`packages/service_XX/src`) interned by `files_by_dir`.
    assert_eq!(
        unique_paths,
        file_count * 2,
        "each unique file path and parent directory should be interned exactly once"
    );
    // Each file declares ~7 unique file-qualified names plus ~10 repeated bare
    // symbol/method/field/receiver names (`SharedService`, `SharedClient`,
    // `handleRequest`, `executeQuery`, `client`, `helper`, etc.). The shared
    // identifiers must deduplicate across all 60 files rather than growing per-use.
    assert!(
        unique_strings < file_count * 8,
        "repeated symbol/receiver names across {file_count} files should deduplicate (got {unique_strings})"
    );
    // The entire interner arena (paths + strings + offsets + hash buckets) should
    // stay tiny (< 64 KiB) for 60 files with repeated identifiers.
    assert!(
        arena_heap_bytes < 64 * 1024,
        "interner arena heap footprint should stay compact (got {arena_heap_bytes} bytes)"
    );
}
