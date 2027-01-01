//! `dc-breaking-check`: Shared, generation-cached breaking-change engine for
//! DevCouncil (`devmap breaking-check`, `devcouncil pr-gate`) and Waylode.
//!
//! Unifies symbol declaration diffing (`preview`), transitive caller impact
//! with updated-in-diff separation, and API route contract checks (`api_impact`
//! and `shape_check`) over arbitrary git commit ranges and in-memory buffers.

mod bindings;
mod cache;
pub mod callers;
pub mod diff_check;
pub mod engine;
pub mod extract;
pub mod git;
pub mod model;
mod returns;
pub mod routes;

pub use diff_check::{
    diff_check_stacked, diff_check_stacked_with_cache, diff_check_store,
    diff_check_store_with_cache, project_breaking_report_to_diff_check,
};
pub use engine::{
    check_buffers, check_range, check_range_cancellable, check_range_stacked,
    check_range_stacked_cancellable, check_range_stacked_with_cache, check_range_with_cache,
    diff_declarations,
};
pub use extract::active_extractor_mode;
pub use model::{
    BreakingCheckOptions, BreakingCheckReport, BreakingFinding, BreakingFindingKind,
    BreakingSeverity, BreakingVerdict, CacheStats, CachedSymbolDecl, CallerImpact, DegradedReason,
    FileBreakingDelta, RouteContractFinding, SymbolDelta, SymbolDeltaKind, DEFAULT_MIN_CONFIDENCE,
    DEFAULT_TRANSITIVE_DEPTH, MAX_TRANSITIVE_DEPTH, SCHEMA_VERSION,
};
