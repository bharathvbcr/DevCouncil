//! Indexed, lazily loaded shard store for [`Resolver`].
//!
//! Instead of streaming and bincode-deserializing a monolithic 50+ MiB
//! `resolver-snapshot.bin.zst` into ~914 MiB of heap allocations on every
//! single-file incremental build, this module partitions [`Resolver`] into:
//! 1. A compact [`ResolverGlobalHeader`] holding scalar metadata, table
//!    summaries (`TableMeta`), `Pass2Universe`, `rust_file_glob_specifiers`,
//!    and small cross-file global tables.
//! 2. Per-file [`FileResolverShard`] records (one per indexed file) holding all
//!    per-file maps/sets and a separate lightweight [`FileSurfaceDigest`] row
//!    for pre-flight validation.
//! 3. Hash-sharded shared tables (`symbol_index`, `type_methods`, `type_fields`,
//!    `selector_symbols`, `go_package_symbols`, `go_package_methods`).
//! 4. Hash-sharded `bucket_fingerprints` (256 shards by `bucket_id & 0xFF`).
//!
//! Cold builds export all shards once (parallel-compressed by `devmap-store`);
//! incremental delta builds open [`Resolver::open_lazy`], hydrate only the
//! shards touched by changed/invalidated files, and write back only the mutated
//! shards via [`Resolver::take_dirty_shard_patch`].

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::deps::{
    self, FileKeyMode, LazyMapBacking, LazySetBacking, SharedShardMode, TableId, TableMeta,
};
use super::index::Pass2Universe;
use super::snapshot::FileSurfaceDigest;
use super::*;

/// Format magic and version header for indexed lazy [`Resolver`] stores.
pub const RESOLVER_INDEX_MAGIC: &[u8; 8] = b"DMRIDX01";

pub(super) const SYMBOL_INDEX_SHARDS: u16 = 512;
pub(super) const TYPE_METHODS_SHARDS: u16 = 256;
pub(super) const TYPE_FIELDS_SHARDS: u16 = 128;
pub(super) const SELECTOR_SYMBOLS_SHARDS: u16 = 64;
pub(super) const GO_PACKAGE_SYMBOLS_SHARDS: u16 = 64;
pub(super) const GO_PACKAGE_METHODS_SHARDS: u16 = 64;
pub(super) const BUCKET_FINGERPRINT_SHARDS: u16 = 256;

/// Backing store trait implemented by `devmap-store` (SQLite sidecar with
/// zstd-compressed shards). All byte slices returned here are uncompressed
/// `bincodec` payloads; compression and byte-read telemetry live in the store.
pub trait ResolverShardStore: Send + Sync {
    /// Read uncompressed bincode bytes of [`FileSurfaceDigest`] for `file_path`.
    fn load_file_surface_digest(&self, file_path: &str) -> Result<Option<Vec<u8>>, String>;

    /// Read uncompressed bincode bytes of [`FileResolverShard`] for `file_path`.
    fn load_file_shard(&self, file_path: &str) -> Result<Option<Vec<u8>>, String>;

    /// Read uncompressed bincode bytes of a shared-table shard `(table_id, shard_id)`.
    fn load_shared_shard(&self, table_id: u16, shard_id: u16) -> Result<Option<Vec<u8>>, String>;

    /// Read uncompressed bincode bytes of a `bucket_fingerprints` shard (`0..256`).
    fn load_bucket_shard(&self, shard_id: u16) -> Result<Option<Vec<u8>>, String>;

    /// Total compressed bytes read from the backing store so far.
    fn bytes_read(&self) -> u64;
}

/// The first failure a lazily loaded [`Resolver`] met while answering from its
/// shard store.
///
/// A table lookup returns `Option`, so a shard that cannot be read or decoded,
/// or one missing for an indexed file, would otherwise read as "no such
/// entry" and resolve to a different graph than a full build with no error
/// raised. The failure is kept here instead, and the caller asks
/// [`Resolver::lazy_error`] before it trusts what the resolver produced.
#[derive(Default)]
pub(super) struct LazyErrorLatch(OnceLock<String>);

impl LazyErrorLatch {
    pub(super) fn record(&self, message: impl FnOnce() -> String) {
        let _ = self.0.get_or_init(message);
    }

    pub(super) fn get(&self) -> Option<&str> {
        self.0.get().map(String::as_str)
    }
}

/// All Category A per-file table entries belonging to a single indexed file.
#[allow(clippy::type_complexity)]
#[derive(Default, Serialize, Deserialize)]
pub(super) struct FileResolverShard {
    pub(super) file_symbols: BTreeMap<String, Vec<String>>,
    pub(super) path_module_bindings: BTreeMap<String, BTreeMap<(Option<String>, String), String>>,
    pub(super) py_search_dirs: BTreeMap<String, PySearchPath>,
    pub(super) rust_site_scope: BTreeMap<String, rust_site_scope::RustFileScope>,
    pub(super) rust_impl_row_files: BTreeSet<String>,
    pub(super) import_bindings: BTreeMap<String, BTreeMap<String, (String, String)>>,
    pub(super) cstyle_included_files: BTreeMap<String, BTreeSet<String>>,
    pub(super) external_imports: BTreeMap<String, BTreeMap<String, String>>,
    pub(super) unindexed_local_imports: BTreeMap<String, BTreeMap<String, String>>,
    pub(super) external_module_roots: BTreeMap<String, BTreeSet<String>>,
    pub(super) local_module_roots: BTreeMap<String, BTreeSet<String>>,
    pub(super) rust_cargo_external_roots: BTreeMap<String, BTreeSet<String>>,
    pub(super) python_import_binds: BTreeMap<String, BTreeMap<String, BTreeSet<PythonImportBind>>>,
    pub(super) py_facts_extracted: BTreeSet<String>,
    pub(super) js_objects: BTreeMap<String, jsobjects::FileObjects>,
    pub(super) go_package_by_file: BTreeMap<String, String>,
    pub(super) swift_module_by_file: BTreeMap<String, Vec<String>>,
    pub(super) jvm_package_by_file: BTreeMap<String, String>,
    pub(super) rust_crate_of_file: BTreeMap<String, String>,
    pub(super) rust_inline_modules: BTreeMap<String, BTreeSet<String>>,
    pub(super) inert_values: BTreeSet<String>,
    // `{file}:`-prefixed string maps/sets
    pub(super) receiver_types: BTreeMap<String, String>,
    pub(super) scoped_receiver_types: BTreeMap<String, String>,
    pub(super) poisoned_receiver_keys: BTreeSet<String>,
    pub(super) declared_types: BTreeMap<String, String>,
    pub(super) field_initializers: BTreeMap<String, String>,
    // `(file, ...)` composite-keyed maps/sets
    pub(super) rust_signatures: BTreeMap<(String, String), String>,
    pub(super) unexported_symbols: BTreeSet<(String, String)>,
    pub(super) shared_identities: BTreeSet<(String, String)>,
    pub(super) return_types: BTreeMap<(String, String), String>,
    pub(super) qualified_names: BTreeMap<(String, String), Option<Arc<str>>>,
    pub(super) symbol_parents: BTreeMap<(String, String), String>,
    pub(super) scope_children: BTreeMap<(String, String, String), Vec<(SymbolKind, Arc<str>)>>,
    pub(super) scope_locals: BTreeSet<(String, String, String)>,
    pub(super) uppercase_local_names: BTreeSet<(String, String)>,
    pub(super) value_imports: BTreeMap<(String, String), (String, String)>,
    pub(super) module_value_types: BTreeMap<(String, String), String>,
    pub(super) module_value_members: BTreeMap<(String, String), BTreeSet<String>>,
    pub(super) module_value_factories: BTreeMap<(String, String), (LangFamily, String)>,
    pub(super) rust_import_targets: BTreeMap<(String, usize, String), (String, String)>,
    pub(super) rust_cfg_bodies: BTreeSet<(String, String)>,
    pub(super) rust_method_impls:
        BTreeMap<(String, String, String), Vec<rust_site_scope::RustImplRecord>>,
    pub(super) rust_local_bindings:
        BTreeMap<(String, String, String), Vec<(usize, RustLocalSummary)>>,
    pub(super) svelte_store_bindings: BTreeMap<(String, Option<String>, String), Option<String>>,
    pub(super) svelte_store_factories: BTreeMap<(String, String), Option<String>>,
    pub(super) python_bases: BTreeMap<(String, String), Vec<String>>,
    pub(super) python_decorated: BTreeSet<(String, String)>,
    pub(super) python_class_enclosers: BTreeMap<(String, String), Vec<(String, bool)>>,
    pub(super) python_scoped_import_bindings:
        BTreeMap<(String, String), BTreeMap<String, Option<(String, String)>>>,
    pub(super) python_ambiguous_scoped_imports: BTreeSet<(String, String)>,
    pub(super) py_local_rebindings: BTreeSet<(String, String, String)>,
    pub(super) py_multi_bound_locals: BTreeSet<(String, String, String)>,
    pub(super) py_callable_params: BTreeSet<(String, String, String)>,
    pub(super) py_attr_assigns: BTreeMap<(String, String, String), Vec<(String, String)>>,
    #[allow(clippy::type_complexity)]
    pub(super) py_tuple_unpacks: BTreeMap<(String, String, String), Vec<(String, usize, usize)>>,
    pub(super) py_return_shapes:
        BTreeMap<(String, String), Vec<devmap_extract::model::PyReturnFact>>,
    pub(super) py_fixtures: BTreeMap<(String, String), Vec<String>>,
    pub(super) py_fixture_functions: BTreeSet<(String, String)>,
    pub(super) py_parametrized_params: BTreeMap<(String, String), (BTreeSet<String>, bool)>,
    pub(super) kotlin_fn_facts: BTreeMap<(String, String), devmap_extract::model::KotlinFnFact>,
    pub(super) kotlin_binding_type_args:
        BTreeMap<(String, String, String), devmap_extract::model::KotlinCallTypeArg>,
    pub(super) cpp_template_fn_facts:
        BTreeMap<(String, String), devmap_extract::model::CppTemplateFnFact>,
    pub(super) cpp_binding_type_args:
        BTreeMap<(String, String, String), Option<devmap_extract::model::CppCallTypeArg>>,
    pub(super) swift_unassigned_type_mentions: BTreeMap<(String, String, String), u32>,
}

impl FileResolverShard {
    /// Entry count of every table this shard holds a slice of, in field order.
    fn table_lens(&self) -> [(&'static str, usize); 64] {
        [
            ("file_symbols", self.file_symbols.len()),
            ("path_module_bindings", self.path_module_bindings.len()),
            ("py_search_dirs", self.py_search_dirs.len()),
            ("rust_site_scope", self.rust_site_scope.len()),
            ("rust_impl_row_files", self.rust_impl_row_files.len()),
            ("import_bindings", self.import_bindings.len()),
            ("cstyle_included_files", self.cstyle_included_files.len()),
            ("external_imports", self.external_imports.len()),
            (
                "unindexed_local_imports",
                self.unindexed_local_imports.len(),
            ),
            ("external_module_roots", self.external_module_roots.len()),
            ("local_module_roots", self.local_module_roots.len()),
            (
                "rust_cargo_external_roots",
                self.rust_cargo_external_roots.len(),
            ),
            ("python_import_binds", self.python_import_binds.len()),
            ("py_facts_extracted", self.py_facts_extracted.len()),
            ("js_objects", self.js_objects.len()),
            ("go_package_by_file", self.go_package_by_file.len()),
            ("swift_module_by_file", self.swift_module_by_file.len()),
            ("jvm_package_by_file", self.jvm_package_by_file.len()),
            ("rust_crate_of_file", self.rust_crate_of_file.len()),
            ("rust_inline_modules", self.rust_inline_modules.len()),
            ("inert_values", self.inert_values.len()),
            ("receiver_types", self.receiver_types.len()),
            ("scoped_receiver_types", self.scoped_receiver_types.len()),
            ("poisoned_receiver_keys", self.poisoned_receiver_keys.len()),
            ("declared_types", self.declared_types.len()),
            ("field_initializers", self.field_initializers.len()),
            ("rust_signatures", self.rust_signatures.len()),
            ("unexported_symbols", self.unexported_symbols.len()),
            ("shared_identities", self.shared_identities.len()),
            ("return_types", self.return_types.len()),
            ("qualified_names", self.qualified_names.len()),
            ("symbol_parents", self.symbol_parents.len()),
            ("scope_children", self.scope_children.len()),
            ("scope_locals", self.scope_locals.len()),
            ("uppercase_local_names", self.uppercase_local_names.len()),
            ("value_imports", self.value_imports.len()),
            ("module_value_types", self.module_value_types.len()),
            ("module_value_members", self.module_value_members.len()),
            ("module_value_factories", self.module_value_factories.len()),
            ("rust_import_targets", self.rust_import_targets.len()),
            ("rust_cfg_bodies", self.rust_cfg_bodies.len()),
            ("rust_method_impls", self.rust_method_impls.len()),
            ("rust_local_bindings", self.rust_local_bindings.len()),
            ("svelte_store_bindings", self.svelte_store_bindings.len()),
            ("svelte_store_factories", self.svelte_store_factories.len()),
            ("python_bases", self.python_bases.len()),
            ("python_decorated", self.python_decorated.len()),
            ("python_class_enclosers", self.python_class_enclosers.len()),
            (
                "python_scoped_import_bindings",
                self.python_scoped_import_bindings.len(),
            ),
            (
                "python_ambiguous_scoped_imports",
                self.python_ambiguous_scoped_imports.len(),
            ),
            ("py_local_rebindings", self.py_local_rebindings.len()),
            ("py_multi_bound_locals", self.py_multi_bound_locals.len()),
            ("py_callable_params", self.py_callable_params.len()),
            ("py_attr_assigns", self.py_attr_assigns.len()),
            ("py_tuple_unpacks", self.py_tuple_unpacks.len()),
            ("py_return_shapes", self.py_return_shapes.len()),
            ("py_fixtures", self.py_fixtures.len()),
            ("py_fixture_functions", self.py_fixture_functions.len()),
            ("py_parametrized_params", self.py_parametrized_params.len()),
            ("kotlin_fn_facts", self.kotlin_fn_facts.len()),
            (
                "kotlin_binding_type_args",
                self.kotlin_binding_type_args.len(),
            ),
            ("cpp_template_fn_facts", self.cpp_template_fn_facts.len()),
            ("cpp_binding_type_args", self.cpp_binding_type_args.len()),
            (
                "swift_unassigned_type_mentions",
                self.swift_unassigned_type_mentions.len(),
            ),
        ]
    }
}

/// Lock-free, 100% safe on-demand cache of per-file [`FileResolverShard`]s.
pub(super) struct FileShardCache {
    store: Arc<dyn ResolverShardStore>,
    /// Sorted list of all indexed file paths (derived from `files_by_dir` in the
    /// global header). Binary search maps a file path to its slot index in
    /// `O(log N)` without allocation.
    known_files: Vec<String>,
    /// Files whose shard has been hydrated into `Resolver`'s in-memory `inner`
    /// maps (mutated only under `&mut Resolver`).
    hydrated: Box<[AtomicBool]>,
    /// Cached read-only shards loaded on demand via `OnceLock`, handing out
    /// `&FileResolverShard` with zero locking and zero `unsafe`.
    slots: Box<[OnceLock<Option<Box<FileResolverShard>>>]>,
    /// `known_files` position by path. Every read of a per-file table on a
    /// lazy resolver starts here, so it is one hash of the path and not a
    /// binary search over strings that share long directory prefixes.
    index: super::jvm_tables::FxMap<Box<str>, u32>,
    errors: Arc<LazyErrorLatch>,
}

/// Where a known file's entries are read from: the resolver's own maps once a
/// delta hydrated the file, otherwise its stored shard.
#[derive(Clone, Copy)]
pub(super) struct FileSlot {
    index: u32,
    pub(super) hydrated: bool,
}

impl FileShardCache {
    pub(super) fn new(
        store: Arc<dyn ResolverShardStore>,
        mut known_files: Vec<String>,
        errors: Arc<LazyErrorLatch>,
    ) -> Self {
        known_files.sort();
        known_files.dedup();
        let n = known_files.len();
        let hydrated = (0..n)
            .map(|_| AtomicBool::new(false))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let slots = (0..n)
            .map(|_| OnceLock::new())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            store,
            index: known_files
                .iter()
                .enumerate()
                .map(|(at, file)| (file.as_str().into(), at as u32))
                .collect(),
            known_files,
            hydrated,
            slots,
            errors,
        }
    }

    /// The slot of `file`, with whether a delta has hydrated it; `None` for a
    /// file the index does not hold.
    #[inline]
    pub(super) fn locate(&self, file: &str) -> Option<FileSlot> {
        let index = *self.index.get(file)?;
        Some(FileSlot {
            index,
            hydrated: self.hydrated[index as usize].load(Ordering::Acquire),
        })
    }

    /// The stored shard of the file at `slot`, loaded on first use. `None`
    /// when it could not be read, which is latched as an error.
    #[inline]
    pub(super) fn shard_at(&self, slot: FileSlot, file: &str) -> Option<&FileResolverShard> {
        self.slots[slot.index as usize]
            .get_or_init(|| self.load_or_latch(file))
            .as_deref()
    }

    fn load_or_latch(&self, file: &str) -> Option<Box<FileResolverShard>> {
        match self.load_from_store(file) {
            Ok(shard) => shard.map(Box::new),
            Err(error) => {
                self.errors.record(|| error);
                None
            }
        }
    }

    pub(super) fn errors(&self) -> &LazyErrorLatch {
        &self.errors
    }

    #[inline]
    fn file_index(&self, file: &str) -> Option<usize> {
        self.index.get(file).map(|at| *at as usize)
    }

    #[inline]
    pub(super) fn known_file_count(&self) -> usize {
        self.known_files.len()
    }

    #[inline]
    pub(super) fn contains_known_file(&self, file: &str) -> bool {
        self.file_index(file).is_some()
    }

    #[inline]
    pub(super) fn is_hydrated(&self, file: &str) -> bool {
        self.file_index(file)
            .is_some_and(|idx| self.hydrated[idx].load(Ordering::Acquire))
    }

    pub(super) fn mark_hydrated(&self, file: &str) {
        if let Some(idx) = self.file_index(file) {
            self.hydrated[idx].store(true, Ordering::Release);
        }
    }

    pub(super) fn get_or_load(&self, file: &str) -> Option<&FileResolverShard> {
        let idx = self.file_index(file)?;
        self.slots[idx]
            .get_or_init(|| self.load_or_latch(file))
            .as_deref()
    }

    /// The stored shard of `file`. Every indexed file has one, so a missing
    /// row for a known file is an error, not an empty shard; a file the index
    /// does not know has none.
    pub(super) fn load_from_store(&self, file: &str) -> Result<Option<FileResolverShard>, String> {
        let Some(bytes) = self.store.load_file_shard(file)? else {
            if self.contains_known_file(file) {
                return Err(format!(
                    "resolver state has no shard for indexed file {file}"
                ));
            }
            return Ok(None);
        };
        let shard: FileResolverShard = bincodec::from_bytes(&bytes)
            .map_err(|e| format!("decode file resolver shard for {file}: {e}"))?;
        Ok(Some(shard))
    }
}

/// Lock-free, 100% safe on-demand cache of hash-sharded `BTreeMap<K, V>` shards.
#[allow(clippy::type_complexity)]
pub(super) struct SharedShardCache<K: Ord, V> {
    table: TableId,
    store: Arc<dyn ResolverShardStore>,
    decode: fn(&[u8]) -> Result<BTreeMap<K, V>, String>,
    hydrated: Box<[AtomicBool]>,
    slots: Box<[OnceLock<Option<Box<BTreeMap<K, V>>>>]>,
    errors: Arc<LazyErrorLatch>,
}

impl<K: Ord + DeserializeOwned, V: DeserializeOwned> SharedShardCache<K, V> {
    pub(super) fn new(
        table: TableId,
        num_shards: u16,
        store: Arc<dyn ResolverShardStore>,
        errors: Arc<LazyErrorLatch>,
    ) -> Self {
        let n = usize::from(num_shards.max(1));
        let hydrated = (0..n)
            .map(|_| AtomicBool::new(false))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let slots = (0..n)
            .map(|_| OnceLock::new())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            table,
            store,
            decode: |bytes| bincodec::from_bytes(bytes).map_err(|e| e.to_string()),
            hydrated,
            slots,
            errors,
        }
    }
}

impl<K: Ord, V> SharedShardCache<K, V> {
    pub(super) fn errors(&self) -> &LazyErrorLatch {
        &self.errors
    }

    #[inline]
    pub(super) fn is_hydrated(&self, shard_id: u16) -> bool {
        self.hydrated
            .get(usize::from(shard_id))
            .is_some_and(|b| b.load(Ordering::Acquire))
    }

    pub(super) fn mark_hydrated(&self, shard_id: u16) {
        if let Some(b) = self.hydrated.get(usize::from(shard_id)) {
            b.store(true, Ordering::Release);
        }
    }

    pub(super) fn get_or_load(&self, shard_id: u16) -> Option<&BTreeMap<K, V>> {
        let slot = self.slots.get(usize::from(shard_id))?;
        slot.get_or_init(|| match self.load_from_store(shard_id) {
            Ok(shard) => shard.map(Box::new),
            Err(error) => {
                self.errors.record(|| error);
                None
            }
        })
        .as_deref()
    }

    pub(super) fn load_from_store(&self, shard_id: u16) -> Result<Option<BTreeMap<K, V>>, String> {
        let Some(bytes) = self.store.load_shared_shard(self.table as u16, shard_id)? else {
            return Ok(None);
        };
        let shard: BTreeMap<K, V> = (self.decode)(&bytes)
            .map_err(|e| format!("decode shared shard ({:?}, {shard_id}): {e}", self.table))?;
        Ok(Some(shard))
    }
}

/// Compact global header stored once in `resolver-state.sqlite` (`resolver_meta`).
/// Holds scalar metadata, `TableMeta` summaries, `Pass2Universe`,
/// `rust_file_glob_specifiers`, and Category C small/global tables.
#[derive(Serialize, Deserialize)]
struct ResolverGlobalHeader {
    manifests_fingerprint: u64,
    fingerprints_built: bool,
    synthetic_go_module_prefix: Option<String>,
    max_indexed_path_depth: TrackedValue<usize>,
    rust_slice_impl_types: TrackedValue<BTreeSet<String>>,
    reexport_glob_cutoff: TrackedValue<Option<ReexportGlobCutoff>>,
    pass2_universe: Pass2Universe,
    rust_file_glob_specifiers: BTreeMap<String, Vec<String>>,
    table_meta: BTreeMap<u16, TableMeta>,
    // Category C small/global tables
    entry_names: TrackedMap<String, Vec<String>>,
    files_by_dir: TrackedMap<String, Vec<String>>,
    py_files_by_name: TrackedMap<String, Vec<String>>,
    unique_basename: TrackedMap<String, Option<String>>,
    rust_crate_roots: TrackedMap<String, Option<String>>,
    rust_crate_dep_roots: TrackedMap<String, BTreeMap<String, Option<String>>>,
    rust_declared_roots: TrackedMap<String, BTreeSet<String>>,
    rust_declared_libs: TrackedMap<String, String>,
    py_package_parents: TrackedMap<String, BTreeSet<String>>,
    reexport_chains: TrackedMap<String, String>,
    ts_export_graph: TrackedMap<String, ts_export_graph::TsModuleExportNode>,
    rust_restricted_reexports: TrackedMap<String, rust_site_scope::RustRestrictedHop>,
    rust_restricted_module_globs:
        TrackedMap<String, Vec<rust_site_scope::RustRestrictedGlobTarget>>,
    rust_glob_collisions: TrackedSet<String>,
    rust_restricted_claims: TrackedSet<String>,
    rust_demoted_chains: TrackedMap<String, rust_site_scope::RustRestrictedHop>,
    rust_module_globs: TrackedMap<String, Vec<String>>,
    rust_opaque_publishers: TrackedSet<String>,
    rust_crate_macros: TrackedMap<String, rust_site_scope::CrateMacros>,
    rust_glob_names: TrackedMap<(String, usize), rust_site_scope::GlobNames>,
    rust_module_graph: rust_site_scope::RustModuleGraph,
    rust_scope_globs: TrackedMap<String, Vec<String>>,
    rust_scope_named: TrackedMap<String, Vec<(String, String)>>,
    default_exports: TrackedMap<String, String>,
    supertypes: TrackedMap<(LangFamily, String), BTreeSet<String>>,
    subtypes: TrackedMap<(LangFamily, String), BTreeSet<String>>,
    ruby_mixin_includers: TrackedMap<String, BTreeSet<String>>,
    python_dynamic_all: TrackedSet<String>,
    star_export_files: TrackedSet<String>,
    structural_types: TrackedMap<structural::StructuralKey, structural::StructuralShape>,
    structural_aliases_by_name: TrackedMap<String, Vec<String>>,
    svelte_store_types: TrackedMap<(String, String), Option<String>>,
    svelte_store_types_by_name: TrackedMap<String, Option<String>>,
    rust_declared_method_names: TrackedSet<String>,
    go_package_member_vetoes: TrackedSet<(String, String, String)>,
    go_package_dirs_unvouched: TrackedSet<String>,
    declaration_loss_scopes: TrackedSet<String>,
    go_constrained_files: TrackedSet<String>,
    go_model: GoModel,
    swift_type_aliases: TrackedMap<String, Vec<devmap_extract::model::SwiftTypeAlias>>,
    swift_type_header_mentions: TrackedSet<(String, String)>,
    jvm_package_symbols: TrackedMap<(String, String), BTreeSet<String>>,
    jvm_unsure_packages: TrackedSet<String>,
    jvm_decl_by_fqn: jvm_tables::FxMap<String, jvm_tables::RowList>,
    jvm_decl_rows: Vec<JvmDecl>,
    jvm_decl_index: std::collections::HashMap<Arc<str>, jvm_tables::FxMap<Arc<str>, usize>>,
    jvm_file_types: std::collections::HashMap<Arc<str>, Vec<usize>>,
    jvm_known_packages: std::collections::HashSet<String>,
    jvm_local_decls: std::collections::HashMap<Arc<str>, Vec<jvm_tables::LocalDecl>>,
    jvm_heritage: std::collections::HashMap<usize, Vec<(String, usize)>>,
    jvm_qualified_types: std::collections::HashMap<Arc<str>, Vec<jvm_tables::QualifiedType>>,
    jvm_imports: std::collections::HashMap<Arc<str>, jvm_imports::FileImports>,
    jvm_type_params: std::collections::HashMap<Arc<str>, Vec<devmap_extract::model::JavaTypeParam>>,
    jvm_ctor_type_spans:
        std::collections::HashMap<Arc<str>, Vec<devmap_extract::model::JavaCtorTypeSpan>>,
    jvm_pre_qualifier_files: std::collections::HashSet<Arc<str>>,
    jvm_pre_qualifier_adjacent: std::collections::HashMap<Arc<str>, Vec<(usize, usize)>>,
    jvm_files_with_java_facts: std::collections::HashSet<Arc<str>>,
    jvm_static_receiver_sites: std::collections::HashMap<Arc<str>, Vec<usize>>,
    jvm_members: jvm_tables::FxMap<(usize, String), jvm_tables::RowList>,
    swift_module_files: TrackedMap<String, BTreeSet<String>>,
    swift_module_symbols: TrackedMap<(String, String), Vec<PackageDecl>>,
    rust_aliased_names: TrackedSet<String>,
    rust_deref_targets: TrackedMap<String, Option<String>>,
    rust_blanket_methods: TrackedMap<String, Vec<(String, String)>>,
    cpp_index: cpp_using::CppIndex,
    csharp_index: csharp_using::CSharpIndex,
    php_index: php_namespace::PhpNamespaceIndex,
}

/// Complete sharded export of a cold-built [`Resolver`], ready for parallel
/// zstd compression and write to `resolver-state.sqlite`.
#[derive(Debug, Clone)]
pub struct ResolverExportedShards {
    /// Uncompressed header bytes (prefixed with [`RESOLVER_INDEX_MAGIC`]).
    pub header_bytes: Vec<u8>,
    /// Per-file `(file_path, surface_digest_bytes, file_shard_bytes)`.
    pub file_shards: Vec<(String, Vec<u8>, Vec<u8>)>,
    /// Shared-table `(table_id, shard_id, shard_bytes)`.
    pub shared_shards: Vec<(u16, u16, Vec<u8>)>,
    /// `bucket_fingerprints` `(shard_id, shard_bytes)`.
    pub bucket_shards: Vec<(u16, Vec<u8>)>,
}

/// Bounded incremental patch exported after [`Resolver::update_extractions_delta`].
#[derive(Debug, Clone, Default)]
pub struct ResolverDeltaPatch {
    /// Updated `table_meta` bytes (only present when `mutated == true`).
    pub updated_table_meta_bytes: Option<Vec<u8>>,
    /// Mutated per-file `(file_path, surface_digest_bytes, file_shard_bytes)`.
    pub file_shards: Vec<(String, Vec<u8>, Vec<u8>)>,
    /// Mutated shared-table `(table_id, shard_id, Option<shard_bytes>)` (`None` = delete empty shard).
    pub shared_shards: Vec<(u16, u16, Option<Vec<u8>>)>,
    /// Mutated `bucket_fingerprints` `(shard_id, Option<shard_bytes>)`.
    pub bucket_shards: Vec<(u16, Option<Vec<u8>>)>,
}

impl ResolverDeltaPatch {
    pub fn is_empty(&self) -> bool {
        self.updated_table_meta_bytes.is_none()
            && self.file_shards.is_empty()
            && self.shared_shards.is_empty()
            && self.bucket_shards.is_empty()
    }
}

/// Runtime state attached to a lazily opened [`Resolver`].
#[allow(clippy::type_complexity)]
pub(super) struct LazyResolverRuntime {
    pub(super) store: Arc<dyn ResolverShardStore>,
    pub(super) file_cache: Arc<FileShardCache>,
    pub(super) symbol_index_cache: Arc<SharedShardCache<String, Vec<IndexedSymbol>>>,
    pub(super) type_methods_cache:
        Arc<SharedShardCache<(LangFamily, String, String), Vec<(String, String)>>>,
    pub(super) type_fields_cache:
        Arc<SharedShardCache<(LangFamily, String, String), Vec<(String, String)>>>,
    pub(super) selector_symbols_cache: Arc<SharedShardCache<String, Vec<SelectorDeclaration>>>,
    pub(super) go_package_symbols_cache:
        Arc<SharedShardCache<(String, String, String), Vec<PackageDecl>>>,
    pub(super) go_package_methods_cache:
        Arc<SharedShardCache<(String, String, String), Vec<(String, String)>>>,
    pub(super) hydrated_bucket_shards: HashSet<u16>,
    pub(super) dirty_files: BTreeSet<String>,
    pub(super) dirty_shared: BTreeSet<(u16, u16)>,
    pub(super) dirty_bucket_shards: BTreeSet<u16>,
    pub(super) pass2_universe: Pass2Universe,
    pub(super) rust_file_glob_specifiers: BTreeMap<String, Vec<String>>,
    pub(super) errors: Arc<LazyErrorLatch>,
}

fn encode_bincode<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    bincodec::to_bytes(value).map_err(|e| e.to_string())
}

pub(super) fn shard_bucket_id(bucket_id: u64) -> u16 {
    (bucket_id & u64::from(BUCKET_FINGERPRINT_SHARDS - 1)) as u16
}

/// Compactly encode sorted `(bucket_id, fingerprint)` entries belonging to
/// `sid` (`bucket_id & 0xFF == sid`). Shifting off the constant low byte and
/// delta-encoding sorted `bucket_id >> 8` keys packs >99.99% of entries into
/// 14 bytes (6-byte delta + 8-byte fingerprint) with zero compression CPU.
pub(super) fn encode_bucket_shard(sid: u16, entries: &[(u64, u64)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + entries.len() * 14);
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    let mut prev_shifted: u64 = 0;
    for &(bid, fp) in entries {
        debug_assert_eq!(shard_bucket_id(bid), sid);
        let shifted = bid >> 8;
        let delta = shifted.saturating_sub(prev_shifted);
        prev_shifted = shifted;
        if delta < (1u64 << 47) {
            let tagged = delta << 1;
            out.extend_from_slice(&tagged.to_le_bytes()[..6]);
        } else {
            out.push(0x01);
            out.extend_from_slice(&delta.to_le_bytes());
        }
        out.extend_from_slice(&fp.to_le_bytes());
    }
    out
}

/// Decode a compact bucket shard produced by [`encode_bucket_shard`].
pub(super) fn decode_bucket_shard(sid: u16, bytes: &[u8]) -> Result<Vec<(u64, u64)>, String> {
    if bytes.len() < 4 {
        return Err(format!(
            "truncated bucket shard {sid}: {} bytes",
            bytes.len()
        ));
    }
    let count = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    let mut out = Vec::with_capacity(count);
    let mut pos = 4usize;
    let mut prev_shifted: u64 = 0;
    let low = u64::from(sid);
    for idx in 0..count {
        if pos >= bytes.len() {
            return Err(format!(
                "truncated bucket shard {sid} at entry {idx}/{count}"
            ));
        }
        let delta = if (bytes[pos] & 1) == 0 {
            if pos + 6 > bytes.len() {
                return Err(format!(
                    "truncated 6-byte delta in bucket shard {sid} at entry {idx}/{count}"
                ));
            }
            let mut buf = [0u8; 8];
            buf[..6].copy_from_slice(&bytes[pos..pos + 6]);
            pos += 6;
            u64::from_le_bytes(buf) >> 1
        } else {
            pos += 1;
            if pos + 8 > bytes.len() {
                return Err(format!(
                    "truncated 8-byte delta in bucket shard {sid} at entry {idx}/{count}"
                ));
            }
            let d = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
            pos += 8;
            d
        };
        if pos + 8 > bytes.len() {
            return Err(format!(
                "truncated fingerprint in bucket shard {sid} at entry {idx}/{count}"
            ));
        }
        let fp = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
        pos += 8;
        prev_shifted = prev_shifted
            .checked_add(delta)
            .ok_or_else(|| format!("bucket_id overflow in bucket shard {sid}"))?;
        let bid = (prev_shifted << 8) | low;
        out.push((bid, fp));
    }
    if pos != bytes.len() {
        return Err(format!(
            "trailing {} bytes in bucket shard {sid}",
            bytes.len() - pos
        ));
    }
    Ok(out)
}

/// Partition a `TrackedMap<K, V>` into `num_shards` hash shards and encode each
/// non-empty shard into `out`.
fn export_shared_map<K, V>(
    map: &TrackedMap<K, V>,
    mode: SharedShardMode,
    out: &mut Vec<(u16, u16, Vec<u8>)>,
) -> Result<(), String>
where
    K: deps::LazyKey + Clone + Serialize,
    V: Clone + Serialize,
{
    let table = map.table_id();
    let mut buckets: BTreeMap<u16, BTreeMap<K, V>> = BTreeMap::new();
    for (k, v) in map.as_untracked() {
        let sid = mode.shard_id(table, k);
        buckets.entry(sid).or_default().insert(k.clone(), v.clone());
    }
    for (sid, shard) in buckets {
        out.push((table as u16, sid, encode_bincode(&shard)?));
    }
    Ok(())
}

/// Extract a single `shard_id` from `map.as_untracked()` and encode it (or
/// return `None` if the shard is now empty).
/// Encode the shards `shard_ids` of `map` in one walk of the table, in
/// `shard_ids` order: `None` for a shard that holds nothing now.
fn export_shared_shards<K, V>(
    map: &TrackedMap<K, V>,
    mode: SharedShardMode,
    shard_ids: &[u16],
) -> Result<Vec<Option<Vec<u8>>>, String>
where
    K: deps::LazyKey + Serialize,
    V: Serialize,
{
    let table = map.table_id();
    let mut shards: BTreeMap<u16, BTreeMap<&K, &V>> = shard_ids
        .iter()
        .map(|&shard_id| (shard_id, BTreeMap::new()))
        .collect();
    if !shards.is_empty() {
        for (k, v) in map.as_untracked() {
            if let Some(shard) = shards.get_mut(&mode.shard_id(table, k)) {
                shard.insert(k, v);
            }
        }
    }
    shard_ids
        .iter()
        .map(|shard_id| {
            let shard = &shards[shard_id];
            if shard.is_empty() {
                Ok(None)
            } else {
                encode_bincode(shard).map(Some)
            }
        })
        .collect()
}

fn insert_arc_map<K: Ord, V>(target: &mut TrackedMap<K, V>, src: BTreeMap<K, V>) {
    for (k, v) in src {
        target.insert(k, v);
    }
}

fn insert_set<K: Ord>(target: &mut TrackedSet<K>, src: BTreeSet<K>) {
    for k in src {
        target.insert(k);
    }
}

impl Resolver {
    /// Returns total compressed bytes read from the lazy shard store (0 for
    /// non-lazy in-memory resolvers).
    pub fn lazy_bytes_read(&self) -> u64 {
        self.lazy_runtime
            .as_ref()
            .map_or(0, |rt| rt.store.bytes_read())
    }

    /// The first failure this lazily loaded resolver met while reading its
    /// shard store, or a read it cannot answer from the shards it holds.
    /// `None` for an in-memory resolver.
    ///
    /// A resolver that reports one may have answered a lookup as "absent"
    /// where a full build finds an entry: what it resolved, and the patch it
    /// would export, must be discarded for a full build.
    pub fn lazy_error(&self) -> Option<&str> {
        self.lazy_runtime.as_ref().and_then(|rt| rt.errors.get())
    }

    /// Returns `true` when this resolver is backed by a lazy shard store.
    pub fn is_lazy(&self) -> bool {
        self.lazy_runtime.is_some()
    }

    /// Load a single file's [`FileSurfaceDigest`] lazily from the backing store
    /// (falling back to `self.file_surface_digests` for non-lazy or hydrated files).
    pub(super) fn get_file_surface_digest(
        &self,
        file: &str,
    ) -> Result<Option<FileSurfaceDigest>, String> {
        if let Some(d) = self.file_surface_digests.get(file) {
            return Ok(Some(d.clone()));
        }
        let Some(rt) = self.lazy_runtime.as_ref() else {
            return Ok(None);
        };
        if !rt.file_cache.contains_known_file(file) {
            return Ok(None);
        }
        let Some(bytes) = rt.store.load_file_surface_digest(file)? else {
            return Ok(None);
        };
        let digest: FileSurfaceDigest = bincodec::from_bytes(&bytes)
            .map_err(|e| format!("decode FileSurfaceDigest for {file}: {e}"))?;
        Ok(Some(digest))
    }

    /// Return the cached `Pass2Universe` if lazy, or build it from `self`.
    pub(super) fn get_or_build_pass2_universe(&self) -> Pass2Universe {
        if let Some(rt) = self.lazy_runtime.as_ref() {
            return rt.pass2_universe.clone();
        }
        self.build_pass2_universe()
    }

    /// Hydrate a single file's [`FileResolverShard`] into `self`'s in-memory
    /// maps so `update_extractions_delta` can mutate it in place.
    pub(super) fn hydrate_file_for_delta(&mut self, file: &str) -> Result<(), String> {
        let Some(rt) = self.lazy_runtime.as_mut() else {
            return Ok(());
        };
        rt.dirty_files.insert(file.to_string());
        if rt.file_cache.is_hydrated(file) {
            return Ok(());
        }
        let shard = match rt.file_cache.load_from_store(file) {
            Ok(shard) => shard,
            Err(error) => {
                rt.errors.record(|| error.clone());
                return Err(error);
            }
        };
        rt.file_cache.mark_hydrated(file);
        let Some(shard) = shard else {
            return Ok(());
        };
        insert_arc_map(&mut self.file_symbols, shard.file_symbols);
        insert_arc_map(&mut self.path_module_bindings, shard.path_module_bindings);
        insert_arc_map(&mut self.py_search_dirs, shard.py_search_dirs);
        insert_arc_map(&mut self.rust_site_scope, shard.rust_site_scope);
        insert_set(&mut self.rust_impl_row_files, shard.rust_impl_row_files);
        insert_arc_map(&mut self.import_bindings, shard.import_bindings);
        insert_arc_map(&mut self.cstyle_included_files, shard.cstyle_included_files);
        insert_arc_map(&mut self.external_imports, shard.external_imports);
        insert_arc_map(
            &mut self.unindexed_local_imports,
            shard.unindexed_local_imports,
        );
        insert_arc_map(&mut self.external_module_roots, shard.external_module_roots);
        insert_arc_map(&mut self.local_module_roots, shard.local_module_roots);
        insert_arc_map(
            &mut self.rust_cargo_external_roots,
            shard.rust_cargo_external_roots,
        );
        insert_arc_map(&mut self.python_import_binds, shard.python_import_binds);
        insert_set(&mut self.py_facts_extracted, shard.py_facts_extracted);
        insert_arc_map(&mut self.js_objects, shard.js_objects);
        insert_arc_map(&mut self.go_package_by_file, shard.go_package_by_file);
        insert_arc_map(&mut self.swift_module_by_file, shard.swift_module_by_file);
        insert_arc_map(&mut self.jvm_package_by_file, shard.jvm_package_by_file);
        insert_arc_map(&mut self.rust_crate_of_file, shard.rust_crate_of_file);
        insert_arc_map(&mut self.rust_inline_modules, shard.rust_inline_modules);
        insert_set(&mut self.inert_values, shard.inert_values);
        insert_arc_map(&mut self.receiver_types, shard.receiver_types);
        insert_arc_map(&mut self.scoped_receiver_types, shard.scoped_receiver_types);
        insert_set(
            &mut self.poisoned_receiver_keys,
            shard.poisoned_receiver_keys,
        );
        insert_arc_map(&mut self.declared_types, shard.declared_types);
        insert_arc_map(&mut self.field_initializers, shard.field_initializers);
        insert_arc_map(&mut self.rust_signatures, shard.rust_signatures);
        insert_set(&mut self.unexported_symbols, shard.unexported_symbols);
        insert_set(&mut self.shared_identities, shard.shared_identities);
        insert_arc_map(&mut self.return_types, shard.return_types);
        insert_arc_map(&mut self.qualified_names, shard.qualified_names);
        insert_arc_map(&mut self.symbol_parents, shard.symbol_parents);
        insert_arc_map(&mut self.scope_children, shard.scope_children);
        insert_set(&mut self.scope_locals, shard.scope_locals);
        insert_set(&mut self.uppercase_local_names, shard.uppercase_local_names);
        insert_arc_map(&mut self.value_imports, shard.value_imports);
        insert_arc_map(&mut self.module_value_types, shard.module_value_types);
        insert_arc_map(&mut self.module_value_members, shard.module_value_members);
        insert_arc_map(
            &mut self.module_value_factories,
            shard.module_value_factories,
        );
        insert_arc_map(&mut self.rust_import_targets, shard.rust_import_targets);
        insert_set(&mut self.rust_cfg_bodies, shard.rust_cfg_bodies);
        insert_arc_map(&mut self.rust_method_impls, shard.rust_method_impls);
        insert_arc_map(&mut self.rust_local_bindings, shard.rust_local_bindings);
        insert_arc_map(&mut self.svelte_store_bindings, shard.svelte_store_bindings);
        insert_arc_map(
            &mut self.svelte_store_factories,
            shard.svelte_store_factories,
        );
        insert_arc_map(&mut self.python_bases, shard.python_bases);
        insert_set(&mut self.python_decorated, shard.python_decorated);
        insert_arc_map(
            &mut self.python_class_enclosers,
            shard.python_class_enclosers,
        );
        insert_arc_map(
            &mut self.python_scoped_import_bindings,
            shard.python_scoped_import_bindings,
        );
        insert_set(
            &mut self.python_ambiguous_scoped_imports,
            shard.python_ambiguous_scoped_imports,
        );
        insert_set(&mut self.py_local_rebindings, shard.py_local_rebindings);
        insert_set(&mut self.py_multi_bound_locals, shard.py_multi_bound_locals);
        insert_set(&mut self.py_callable_params, shard.py_callable_params);
        insert_arc_map(&mut self.py_attr_assigns, shard.py_attr_assigns);
        insert_arc_map(&mut self.py_tuple_unpacks, shard.py_tuple_unpacks);
        insert_arc_map(&mut self.py_return_shapes, shard.py_return_shapes);
        insert_arc_map(&mut self.py_fixtures, shard.py_fixtures);
        insert_set(&mut self.py_fixture_functions, shard.py_fixture_functions);
        insert_arc_map(
            &mut self.py_parametrized_params,
            shard.py_parametrized_params,
        );
        insert_arc_map(&mut self.kotlin_fn_facts, shard.kotlin_fn_facts);
        insert_arc_map(
            &mut self.kotlin_binding_type_args,
            shard.kotlin_binding_type_args,
        );
        insert_arc_map(&mut self.cpp_template_fn_facts, shard.cpp_template_fn_facts);
        insert_arc_map(&mut self.cpp_binding_type_args, shard.cpp_binding_type_args);
        insert_arc_map(
            &mut self.swift_unassigned_type_mentions,
            shard.swift_unassigned_type_mentions,
        );
        Ok(())
    }

    /// Hydrate a single shared-table shard `(table, shard_id)` into `self` for
    /// in-place delta mutation.
    pub(super) fn hydrate_shared_shard_for_delta(
        &mut self,
        table: TableId,
        shard_id: u16,
    ) -> Result<(), String> {
        let Some(rt) = self.lazy_runtime.as_mut() else {
            return Ok(());
        };
        rt.dirty_shared.insert((table as u16, shard_id));
        match table {
            TableId::SymbolIndex => {
                if rt.symbol_index_cache.is_hydrated(shard_id) {
                    return Ok(());
                }
                let loaded = rt.symbol_index_cache.load_from_store(shard_id)?;
                rt.symbol_index_cache.mark_hydrated(shard_id);
                if let Some(shard) = loaded {
                    insert_arc_map(&mut self.symbol_index, shard);
                }
            }
            TableId::TypeMethods => {
                if rt.type_methods_cache.is_hydrated(shard_id) {
                    return Ok(());
                }
                let loaded = rt.type_methods_cache.load_from_store(shard_id)?;
                rt.type_methods_cache.mark_hydrated(shard_id);
                if let Some(shard) = loaded {
                    insert_arc_map(&mut self.type_methods, shard);
                }
            }
            TableId::TypeFields => {
                if rt.type_fields_cache.is_hydrated(shard_id) {
                    return Ok(());
                }
                let loaded = rt.type_fields_cache.load_from_store(shard_id)?;
                rt.type_fields_cache.mark_hydrated(shard_id);
                if let Some(shard) = loaded {
                    insert_arc_map(&mut self.type_fields, shard);
                }
            }
            TableId::SelectorSymbols => {
                if rt.selector_symbols_cache.is_hydrated(shard_id) {
                    return Ok(());
                }
                let loaded = rt.selector_symbols_cache.load_from_store(shard_id)?;
                rt.selector_symbols_cache.mark_hydrated(shard_id);
                if let Some(shard) = loaded {
                    insert_arc_map(&mut self.selector_symbols, shard);
                }
            }
            TableId::GoPackageSymbols => {
                if rt.go_package_symbols_cache.is_hydrated(shard_id) {
                    return Ok(());
                }
                let loaded = rt.go_package_symbols_cache.load_from_store(shard_id)?;
                rt.go_package_symbols_cache.mark_hydrated(shard_id);
                if let Some(shard) = loaded {
                    insert_arc_map(&mut self.go_package_symbols, shard);
                }
            }
            TableId::GoPackageMethods => {
                if rt.go_package_methods_cache.is_hydrated(shard_id) {
                    return Ok(());
                }
                let loaded = rt.go_package_methods_cache.load_from_store(shard_id)?;
                rt.go_package_methods_cache.mark_hydrated(shard_id);
                if let Some(shard) = loaded {
                    insert_arc_map(&mut self.go_package_methods, shard);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Build a [`FileResolverShard`] for a single file from `self`'s in-memory
    /// maps (used both on cold export and dirty delta export).
    fn collect_single_file_shard(&self, file: &str) -> FileResolverShard {
        let mut s = FileResolverShard::default();

        macro_rules! copy_direct_map {
            ($field:ident) => {
                if let Some(v) = self.$field.as_untracked().get(file) {
                    s.$field.insert(file.to_string(), v.clone());
                }
            };
        }
        macro_rules! copy_direct_set {
            ($field:ident) => {
                if self.$field.as_untracked().contains(file) {
                    s.$field.insert(file.to_string());
                }
            };
        }
        macro_rules! copy_prefix_map {
            ($field:ident, $prefix:expr) => {
                for (k, v) in self.$field.as_untracked().range($prefix.to_string()..) {
                    if !k.starts_with($prefix) {
                        break;
                    }
                    s.$field.insert(k.clone(), v.clone());
                }
            };
        }
        macro_rules! copy_prefix_set {
            ($field:ident, $prefix:expr) => {
                for k in self.$field.as_untracked().range($prefix.to_string()..) {
                    if !k.starts_with($prefix) {
                        break;
                    }
                    s.$field.insert(k.clone());
                }
            };
        }
        macro_rules! copy_tuple2_map {
            ($field:ident, $second_default:expr) => {
                for (k, v) in self
                    .$field
                    .as_untracked()
                    .range((file.to_string(), $second_default)..)
                {
                    if k.0 != file {
                        break;
                    }
                    s.$field.insert(k.clone(), v.clone());
                }
            };
        }
        macro_rules! copy_tuple2_set {
            ($field:ident, $second_default:expr) => {
                for k in self
                    .$field
                    .as_untracked()
                    .range((file.to_string(), $second_default)..)
                {
                    if k.0 != file {
                        break;
                    }
                    s.$field.insert(k.clone());
                }
            };
        }
        macro_rules! copy_tuple3_map {
            ($field:ident, $b:expr, $c:expr) => {
                for (k, v) in self
                    .$field
                    .as_untracked()
                    .range((file.to_string(), $b, $c)..)
                {
                    if k.0 != file {
                        break;
                    }
                    s.$field.insert(k.clone(), v.clone());
                }
            };
        }
        macro_rules! copy_tuple3_set {
            ($field:ident, $b:expr, $c:expr) => {
                for k in self
                    .$field
                    .as_untracked()
                    .range((file.to_string(), $b, $c)..)
                {
                    if k.0 != file {
                        break;
                    }
                    s.$field.insert(k.clone());
                }
            };
        }

        copy_direct_map!(file_symbols);
        copy_direct_map!(path_module_bindings);
        copy_direct_map!(py_search_dirs);
        copy_direct_map!(rust_site_scope);
        copy_direct_set!(rust_impl_row_files);
        copy_direct_map!(import_bindings);
        copy_direct_map!(cstyle_included_files);
        copy_direct_map!(external_imports);
        copy_direct_map!(unindexed_local_imports);
        copy_direct_map!(external_module_roots);
        copy_direct_map!(local_module_roots);
        copy_direct_map!(rust_cargo_external_roots);
        copy_direct_map!(python_import_binds);
        copy_direct_set!(py_facts_extracted);
        copy_direct_map!(js_objects);
        copy_direct_map!(go_package_by_file);
        copy_direct_map!(swift_module_by_file);
        copy_direct_map!(jvm_package_by_file);
        copy_direct_map!(rust_crate_of_file);
        copy_direct_map!(rust_inline_modules);

        let double_colon = format!("{file}::");
        copy_prefix_set!(inert_values, double_colon.as_str());

        let colon = format!("{file}:");
        copy_prefix_map!(receiver_types, colon.as_str());
        copy_prefix_map!(scoped_receiver_types, colon.as_str());
        copy_prefix_set!(poisoned_receiver_keys, colon.as_str());
        copy_prefix_map!(declared_types, colon.as_str());
        copy_prefix_map!(field_initializers, colon.as_str());

        copy_tuple2_map!(rust_signatures, String::new());
        copy_tuple2_set!(unexported_symbols, String::new());
        copy_tuple2_set!(shared_identities, String::new());
        copy_tuple2_map!(return_types, String::new());
        copy_tuple2_map!(qualified_names, String::new());
        copy_tuple2_map!(symbol_parents, String::new());
        copy_tuple3_map!(scope_children, String::new(), String::new());
        copy_tuple3_set!(scope_locals, String::new(), String::new());
        copy_tuple2_set!(uppercase_local_names, String::new());
        copy_tuple2_map!(value_imports, String::new());
        copy_tuple2_map!(module_value_types, String::new());
        copy_tuple2_map!(module_value_members, String::new());
        copy_tuple2_map!(module_value_factories, String::new());
        copy_tuple3_map!(rust_import_targets, 0usize, String::new());
        copy_tuple2_set!(rust_cfg_bodies, String::new());
        copy_tuple3_map!(rust_method_impls, String::new(), String::new());
        copy_tuple3_map!(rust_local_bindings, String::new(), String::new());
        copy_tuple3_map!(svelte_store_bindings, None, String::new());
        copy_tuple2_map!(svelte_store_factories, String::new());
        copy_tuple2_map!(python_bases, String::new());
        copy_tuple2_set!(python_decorated, String::new());
        copy_tuple2_map!(python_class_enclosers, String::new());
        copy_tuple2_map!(python_scoped_import_bindings, String::new());
        copy_tuple2_set!(python_ambiguous_scoped_imports, String::new());
        copy_tuple3_set!(py_local_rebindings, String::new(), String::new());
        copy_tuple3_set!(py_multi_bound_locals, String::new(), String::new());
        copy_tuple3_set!(py_callable_params, String::new(), String::new());
        copy_tuple3_map!(py_attr_assigns, String::new(), String::new());
        copy_tuple3_map!(py_tuple_unpacks, String::new(), String::new());
        copy_tuple2_map!(py_return_shapes, String::new());
        copy_tuple2_map!(py_fixtures, String::new());
        copy_tuple2_set!(py_fixture_functions, String::new());
        copy_tuple2_map!(py_parametrized_params, String::new());
        copy_tuple2_map!(kotlin_fn_facts, String::new());
        copy_tuple3_map!(kotlin_binding_type_args, String::new(), String::new());
        copy_tuple2_map!(cpp_template_fn_facts, String::new());
        copy_tuple3_map!(cpp_binding_type_args, String::new(), String::new());
        copy_tuple3_map!(swift_unassigned_type_mentions, String::new(), String::new());

        s
    }

    /// Entry count of every per-file table, in [`FileResolverShard`] field order.
    fn file_table_lens(&self) -> [(&'static str, usize); 64] {
        [
            ("file_symbols", self.file_symbols.as_untracked().len()),
            (
                "path_module_bindings",
                self.path_module_bindings.as_untracked().len(),
            ),
            ("py_search_dirs", self.py_search_dirs.as_untracked().len()),
            ("rust_site_scope", self.rust_site_scope.as_untracked().len()),
            (
                "rust_impl_row_files",
                self.rust_impl_row_files.as_untracked().len(),
            ),
            ("import_bindings", self.import_bindings.as_untracked().len()),
            (
                "cstyle_included_files",
                self.cstyle_included_files.as_untracked().len(),
            ),
            (
                "external_imports",
                self.external_imports.as_untracked().len(),
            ),
            (
                "unindexed_local_imports",
                self.unindexed_local_imports.as_untracked().len(),
            ),
            (
                "external_module_roots",
                self.external_module_roots.as_untracked().len(),
            ),
            (
                "local_module_roots",
                self.local_module_roots.as_untracked().len(),
            ),
            (
                "rust_cargo_external_roots",
                self.rust_cargo_external_roots.as_untracked().len(),
            ),
            (
                "python_import_binds",
                self.python_import_binds.as_untracked().len(),
            ),
            (
                "py_facts_extracted",
                self.py_facts_extracted.as_untracked().len(),
            ),
            ("js_objects", self.js_objects.as_untracked().len()),
            (
                "go_package_by_file",
                self.go_package_by_file.as_untracked().len(),
            ),
            (
                "swift_module_by_file",
                self.swift_module_by_file.as_untracked().len(),
            ),
            (
                "jvm_package_by_file",
                self.jvm_package_by_file.as_untracked().len(),
            ),
            (
                "rust_crate_of_file",
                self.rust_crate_of_file.as_untracked().len(),
            ),
            (
                "rust_inline_modules",
                self.rust_inline_modules.as_untracked().len(),
            ),
            ("inert_values", self.inert_values.as_untracked().len()),
            ("receiver_types", self.receiver_types.as_untracked().len()),
            (
                "scoped_receiver_types",
                self.scoped_receiver_types.as_untracked().len(),
            ),
            (
                "poisoned_receiver_keys",
                self.poisoned_receiver_keys.as_untracked().len(),
            ),
            ("declared_types", self.declared_types.as_untracked().len()),
            (
                "field_initializers",
                self.field_initializers.as_untracked().len(),
            ),
            ("rust_signatures", self.rust_signatures.as_untracked().len()),
            (
                "unexported_symbols",
                self.unexported_symbols.as_untracked().len(),
            ),
            (
                "shared_identities",
                self.shared_identities.as_untracked().len(),
            ),
            ("return_types", self.return_types.as_untracked().len()),
            ("qualified_names", self.qualified_names.as_untracked().len()),
            ("symbol_parents", self.symbol_parents.as_untracked().len()),
            ("scope_children", self.scope_children.as_untracked().len()),
            ("scope_locals", self.scope_locals.as_untracked().len()),
            (
                "uppercase_local_names",
                self.uppercase_local_names.as_untracked().len(),
            ),
            ("value_imports", self.value_imports.as_untracked().len()),
            (
                "module_value_types",
                self.module_value_types.as_untracked().len(),
            ),
            (
                "module_value_members",
                self.module_value_members.as_untracked().len(),
            ),
            (
                "module_value_factories",
                self.module_value_factories.as_untracked().len(),
            ),
            (
                "rust_import_targets",
                self.rust_import_targets.as_untracked().len(),
            ),
            ("rust_cfg_bodies", self.rust_cfg_bodies.as_untracked().len()),
            (
                "rust_method_impls",
                self.rust_method_impls.as_untracked().len(),
            ),
            (
                "rust_local_bindings",
                self.rust_local_bindings.as_untracked().len(),
            ),
            (
                "svelte_store_bindings",
                self.svelte_store_bindings.as_untracked().len(),
            ),
            (
                "svelte_store_factories",
                self.svelte_store_factories.as_untracked().len(),
            ),
            ("python_bases", self.python_bases.as_untracked().len()),
            (
                "python_decorated",
                self.python_decorated.as_untracked().len(),
            ),
            (
                "python_class_enclosers",
                self.python_class_enclosers.as_untracked().len(),
            ),
            (
                "python_scoped_import_bindings",
                self.python_scoped_import_bindings.as_untracked().len(),
            ),
            (
                "python_ambiguous_scoped_imports",
                self.python_ambiguous_scoped_imports.as_untracked().len(),
            ),
            (
                "py_local_rebindings",
                self.py_local_rebindings.as_untracked().len(),
            ),
            (
                "py_multi_bound_locals",
                self.py_multi_bound_locals.as_untracked().len(),
            ),
            (
                "py_callable_params",
                self.py_callable_params.as_untracked().len(),
            ),
            ("py_attr_assigns", self.py_attr_assigns.as_untracked().len()),
            (
                "py_tuple_unpacks",
                self.py_tuple_unpacks.as_untracked().len(),
            ),
            (
                "py_return_shapes",
                self.py_return_shapes.as_untracked().len(),
            ),
            ("py_fixtures", self.py_fixtures.as_untracked().len()),
            (
                "py_fixture_functions",
                self.py_fixture_functions.as_untracked().len(),
            ),
            (
                "py_parametrized_params",
                self.py_parametrized_params.as_untracked().len(),
            ),
            ("kotlin_fn_facts", self.kotlin_fn_facts.as_untracked().len()),
            (
                "kotlin_binding_type_args",
                self.kotlin_binding_type_args.as_untracked().len(),
            ),
            (
                "cpp_template_fn_facts",
                self.cpp_template_fn_facts.as_untracked().len(),
            ),
            (
                "cpp_binding_type_args",
                self.cpp_binding_type_args.as_untracked().len(),
            ),
            (
                "swift_unassigned_type_mentions",
                self.swift_unassigned_type_mentions.as_untracked().len(),
            ),
        ]
    }

    /// Export a cold-built [`Resolver`] into partitioned, indexed shards ready
    /// for parallel zstd compression and persistence in `resolver-state.sqlite`.
    pub fn export_indexed_shards(&self) -> Result<ResolverExportedShards, String> {
        if !self.can_snapshot() {
            return Err("resolver is not eligible for indexed snapshotting".to_string());
        }
        if self.lazy_runtime.is_some() {
            return Err("cannot full-export a lazily loaded resolver".to_string());
        }

        let rust_file_glob_specifiers: BTreeMap<String, Vec<String>> = self
            .rust_site_scope
            .as_untracked()
            .iter()
            .filter_map(|(file, scope)| {
                let globs = scope.glob_specifiers();
                (!globs.is_empty()).then(|| (file.clone(), globs))
            })
            .collect();

        #[derive(Serialize)]
        struct ResolverGlobalHeaderRef<'a> {
            manifests_fingerprint: u64,
            fingerprints_built: bool,
            synthetic_go_module_prefix: &'a Option<String>,
            max_indexed_path_depth: &'a TrackedValue<usize>,
            rust_slice_impl_types: &'a TrackedValue<BTreeSet<String>>,
            reexport_glob_cutoff: &'a TrackedValue<Option<ReexportGlobCutoff>>,
            pass2_universe: Pass2Universe,
            rust_file_glob_specifiers: BTreeMap<String, Vec<String>>,
            table_meta: &'a BTreeMap<u16, TableMeta>,
            entry_names: &'a TrackedMap<String, Vec<String>>,
            files_by_dir: &'a TrackedMap<String, Vec<String>>,
            py_files_by_name: &'a TrackedMap<String, Vec<String>>,
            unique_basename: &'a TrackedMap<String, Option<String>>,
            rust_crate_roots: &'a TrackedMap<String, Option<String>>,
            rust_crate_dep_roots: &'a TrackedMap<String, BTreeMap<String, Option<String>>>,
            rust_declared_roots: &'a TrackedMap<String, BTreeSet<String>>,
            rust_declared_libs: &'a TrackedMap<String, String>,
            py_package_parents: &'a TrackedMap<String, BTreeSet<String>>,
            reexport_chains: &'a TrackedMap<String, String>,
            ts_export_graph: &'a TrackedMap<String, ts_export_graph::TsModuleExportNode>,
            rust_restricted_reexports: &'a TrackedMap<String, rust_site_scope::RustRestrictedHop>,
            rust_restricted_module_globs:
                &'a TrackedMap<String, Vec<rust_site_scope::RustRestrictedGlobTarget>>,
            rust_glob_collisions: &'a TrackedSet<String>,
            rust_restricted_claims: &'a TrackedSet<String>,
            rust_demoted_chains: &'a TrackedMap<String, rust_site_scope::RustRestrictedHop>,
            rust_module_globs: &'a TrackedMap<String, Vec<String>>,
            rust_opaque_publishers: &'a TrackedSet<String>,
            rust_crate_macros: &'a TrackedMap<String, rust_site_scope::CrateMacros>,
            rust_glob_names: &'a TrackedMap<(String, usize), rust_site_scope::GlobNames>,
            rust_module_graph: &'a rust_site_scope::RustModuleGraph,
            rust_scope_globs: &'a TrackedMap<String, Vec<String>>,
            rust_scope_named: &'a TrackedMap<String, Vec<(String, String)>>,
            default_exports: &'a TrackedMap<String, String>,
            supertypes: &'a TrackedMap<(LangFamily, String), BTreeSet<String>>,
            subtypes: &'a TrackedMap<(LangFamily, String), BTreeSet<String>>,
            ruby_mixin_includers: &'a TrackedMap<String, BTreeSet<String>>,
            python_dynamic_all: &'a TrackedSet<String>,
            star_export_files: &'a TrackedSet<String>,
            structural_types:
                &'a TrackedMap<structural::StructuralKey, structural::StructuralShape>,
            structural_aliases_by_name: &'a TrackedMap<String, Vec<String>>,
            svelte_store_types: &'a TrackedMap<(String, String), Option<String>>,
            svelte_store_types_by_name: &'a TrackedMap<String, Option<String>>,
            rust_declared_method_names: &'a TrackedSet<String>,
            go_package_member_vetoes: &'a TrackedSet<(String, String, String)>,
            go_package_dirs_unvouched: &'a TrackedSet<String>,
            declaration_loss_scopes: &'a TrackedSet<String>,
            go_constrained_files: &'a TrackedSet<String>,
            go_model: &'a GoModel,
            swift_type_aliases: &'a TrackedMap<String, Vec<devmap_extract::model::SwiftTypeAlias>>,
            swift_type_header_mentions: &'a TrackedSet<(String, String)>,
            jvm_package_symbols: &'a TrackedMap<(String, String), BTreeSet<String>>,
            jvm_unsure_packages: &'a TrackedSet<String>,
            jvm_decl_by_fqn: &'a jvm_tables::FxMap<String, jvm_tables::RowList>,
            jvm_decl_rows: &'a Vec<JvmDecl>,
            jvm_decl_index:
                &'a std::collections::HashMap<Arc<str>, jvm_tables::FxMap<Arc<str>, usize>>,
            jvm_file_types: &'a std::collections::HashMap<Arc<str>, Vec<usize>>,
            jvm_known_packages: &'a std::collections::HashSet<String>,
            jvm_local_decls: &'a std::collections::HashMap<Arc<str>, Vec<jvm_tables::LocalDecl>>,
            jvm_heritage: &'a std::collections::HashMap<usize, Vec<(String, usize)>>,
            jvm_qualified_types:
                &'a std::collections::HashMap<Arc<str>, Vec<jvm_tables::QualifiedType>>,
            jvm_imports: &'a std::collections::HashMap<Arc<str>, jvm_imports::FileImports>,
            jvm_type_params:
                &'a std::collections::HashMap<Arc<str>, Vec<devmap_extract::model::JavaTypeParam>>,
            jvm_ctor_type_spans: &'a std::collections::HashMap<
                Arc<str>,
                Vec<devmap_extract::model::JavaCtorTypeSpan>,
            >,
            jvm_pre_qualifier_files: &'a std::collections::HashSet<Arc<str>>,
            jvm_pre_qualifier_adjacent:
                &'a std::collections::HashMap<Arc<str>, Vec<(usize, usize)>>,
            jvm_files_with_java_facts: &'a std::collections::HashSet<Arc<str>>,
            jvm_static_receiver_sites: &'a std::collections::HashMap<Arc<str>, Vec<usize>>,
            jvm_members: &'a jvm_tables::FxMap<(usize, String), jvm_tables::RowList>,
            swift_module_files: &'a TrackedMap<String, BTreeSet<String>>,
            swift_module_symbols: &'a TrackedMap<(String, String), Vec<PackageDecl>>,
            rust_aliased_names: &'a TrackedSet<String>,
            rust_deref_targets: &'a TrackedMap<String, Option<String>>,
            rust_blanket_methods: &'a TrackedMap<String, Vec<(String, String)>>,
            cpp_index: &'a cpp_using::CppIndex,
            csharp_index: &'a csharp_using::CSharpIndex,
            php_index: &'a php_namespace::PhpNamespaceIndex,
        }

        let header = ResolverGlobalHeaderRef {
            manifests_fingerprint: self.manifests_fingerprint,
            fingerprints_built: self.fingerprints_built,
            synthetic_go_module_prefix: &self.synthetic_go_module_prefix,
            max_indexed_path_depth: &self.max_indexed_path_depth,
            rust_slice_impl_types: &self.rust_slice_impl_types,
            reexport_glob_cutoff: &self.reexport_glob_cutoff,
            pass2_universe: self.build_pass2_universe(),
            rust_file_glob_specifiers,
            table_meta: &self.table_meta,
            entry_names: &self.entry_names,
            files_by_dir: &self.files_by_dir,
            py_files_by_name: &self.py_files_by_name,
            unique_basename: &self.unique_basename,
            rust_crate_roots: &self.rust_crate_roots,
            rust_crate_dep_roots: &self.rust_crate_dep_roots,
            rust_declared_roots: &self.rust_declared_roots,
            rust_declared_libs: &self.rust_declared_libs,
            py_package_parents: &self.py_package_parents,
            reexport_chains: &self.reexport_chains,
            ts_export_graph: &self.ts_export_graph,
            rust_restricted_reexports: &self.rust_restricted_reexports,
            rust_restricted_module_globs: &self.rust_restricted_module_globs,
            rust_glob_collisions: &self.rust_glob_collisions,
            rust_restricted_claims: &self.rust_restricted_claims,
            rust_demoted_chains: &self.rust_demoted_chains,
            rust_module_globs: &self.rust_module_globs,
            rust_opaque_publishers: &self.rust_opaque_publishers,
            rust_crate_macros: &self.rust_crate_macros,
            rust_glob_names: &self.rust_glob_names,
            rust_module_graph: &self.rust_module_graph,
            rust_scope_globs: &self.rust_scope_globs,
            rust_scope_named: &self.rust_scope_named,
            default_exports: &self.default_exports,
            supertypes: &self.supertypes,
            subtypes: &self.subtypes,
            ruby_mixin_includers: &self.ruby_mixin_includers,
            python_dynamic_all: &self.python_dynamic_all,
            star_export_files: &self.star_export_files,
            structural_types: &self.structural_types,
            structural_aliases_by_name: &self.structural_aliases_by_name,
            svelte_store_types: &self.svelte_store_types,
            svelte_store_types_by_name: &self.svelte_store_types_by_name,
            rust_declared_method_names: &self.rust_declared_method_names,
            go_package_member_vetoes: &self.go_package_member_vetoes,
            go_package_dirs_unvouched: &self.go_package_dirs_unvouched,
            declaration_loss_scopes: &self.declaration_loss_scopes,
            go_constrained_files: &self.go_constrained_files,
            go_model: &self.go_model,
            swift_type_aliases: &self.swift_type_aliases,
            swift_type_header_mentions: &self.swift_type_header_mentions,
            jvm_package_symbols: &self.jvm_package_symbols,
            jvm_unsure_packages: &self.jvm_unsure_packages,
            jvm_decl_by_fqn: &self.jvm_decl_by_fqn,
            jvm_decl_rows: &self.jvm_decl_rows,
            jvm_decl_index: &self.jvm_decl_index,
            jvm_file_types: &self.jvm_file_types,
            jvm_known_packages: &self.jvm_known_packages,
            jvm_local_decls: &self.jvm_local_decls,
            jvm_heritage: &self.jvm_heritage,
            jvm_qualified_types: &self.jvm_qualified_types,
            jvm_imports: &self.jvm_imports,
            jvm_type_params: &self.jvm_type_params,
            jvm_ctor_type_spans: &self.jvm_ctor_type_spans,
            jvm_pre_qualifier_files: &self.jvm_pre_qualifier_files,
            jvm_pre_qualifier_adjacent: &self.jvm_pre_qualifier_adjacent,
            jvm_files_with_java_facts: &self.jvm_files_with_java_facts,
            jvm_static_receiver_sites: &self.jvm_static_receiver_sites,
            jvm_members: &self.jvm_members,
            swift_module_files: &self.swift_module_files,
            swift_module_symbols: &self.swift_module_symbols,
            rust_aliased_names: &self.rust_aliased_names,
            rust_deref_targets: &self.rust_deref_targets,
            rust_blanket_methods: &self.rust_blanket_methods,
            cpp_index: &self.cpp_index,
            csharp_index: &self.csharp_index,
            php_index: &self.php_index,
        };

        let mut header_bytes = Vec::new();
        bincodec::write_sidecar_header(&mut header_bytes, RESOLVER_INDEX_MAGIC)?;
        bincodec::to_writer(&mut header_bytes, &header).map_err(|e| e.to_string())?;

        // Build per-file shards in parallel using Rayon.
        let all_files: Vec<&String> = self.file_symbols.as_untracked().keys().collect();
        // A lazy lookup finds a `{file}:...` key's shard by the text before
        // its first `:`, so a path holding one cannot be found again.
        if let Some(path) = all_files.iter().find(|path| path.contains(':')) {
            return Err(format!(
                "indexed path {path} contains ':', which the indexed resolver state cannot key"
            ));
        }
        type CountedShard = ((String, Vec<u8>, Vec<u8>), [usize; 64]);
        let counted: Vec<CountedShard> = all_files
            .par_iter()
            .map(|&file| {
                let digest = self
                    .file_surface_digests
                    .get(file)
                    .cloned()
                    .unwrap_or_default();
                let digest_bytes = encode_bincode(&digest)?;
                let shard = self.collect_single_file_shard(file);
                let shard_bytes = encode_bincode(&shard)?;
                Ok((
                    (file.clone(), digest_bytes, shard_bytes),
                    shard.table_lens().map(|(_, len)| len),
                ))
            })
            .collect::<Result<Vec<_>, String>>()?;
        // Every entry of a per-file table must land in the shard of the file
        // its key names. One that does not (a key that is not file-first, or
        // names a file with no shard) would be absent from every lazy lookup
        // while a full build still reads it, so the export is refused.
        let mut exported = [0usize; 64];
        for (_, lens) in &counted {
            for (total, len) in exported.iter_mut().zip(lens) {
                *total += len;
            }
        }
        for ((table, held), exported) in self.file_table_lens().into_iter().zip(exported) {
            if held != exported {
                return Err(format!(
                    "resolver table {table} holds {held} entries but its file shards hold {exported}"
                ));
            }
        }
        let file_shards: Vec<(String, Vec<u8>, Vec<u8>)> =
            counted.into_iter().map(|(shard, _)| shard).collect();

        // Export shared-table shards.
        let mut shared_shards = Vec::new();
        export_shared_map(
            &self.symbol_index,
            SharedShardMode::ByBucket(SYMBOL_INDEX_SHARDS),
            &mut shared_shards,
        )?;
        export_shared_map(
            &self.type_methods,
            SharedShardMode::ByTypeGroup(TYPE_METHODS_SHARDS),
            &mut shared_shards,
        )?;
        export_shared_map(
            &self.type_fields,
            SharedShardMode::ByTypeGroup(TYPE_FIELDS_SHARDS),
            &mut shared_shards,
        )?;
        export_shared_map(
            &self.selector_symbols,
            SharedShardMode::ByBucket(SELECTOR_SYMBOLS_SHARDS),
            &mut shared_shards,
        )?;
        export_shared_map(
            &self.go_package_symbols,
            SharedShardMode::ByBucket(GO_PACKAGE_SYMBOLS_SHARDS),
            &mut shared_shards,
        )?;
        export_shared_map(
            &self.go_package_methods,
            SharedShardMode::ByBucket(GO_PACKAGE_METHODS_SHARDS),
            &mut shared_shards,
        )?;

        // Export `bucket_fingerprints` partitioned into 256 shards.
        let mut bucket_groups: Vec<Vec<(u64, u64)>> =
            vec![Vec::new(); usize::from(BUCKET_FINGERPRINT_SHARDS)];
        for (&bid, &fp) in &self.bucket_fingerprints {
            bucket_groups[usize::from(shard_bucket_id(bid))].push((bid, fp));
        }
        let mut bucket_shards = Vec::new();
        for (sid, mut entries) in bucket_groups.into_iter().enumerate() {
            if entries.is_empty() {
                continue;
            }
            entries.sort_unstable_by_key(|&(bid, _)| bid);
            let sid_u16 = sid as u16;
            bucket_shards.push((sid_u16, encode_bucket_shard(sid_u16, &entries)));
        }

        Ok(ResolverExportedShards {
            header_bytes,
            file_shards,
            shared_shards,
            bucket_shards,
        })
    }

    /// Open a lazily backed [`Resolver`] from `header_bytes` (plus optional
    /// updated `table_meta_bytes` from prior incremental patches) and a
    /// [`ResolverShardStore`], verifying header magic, format version,
    /// `manifests_fingerprint`, and disabled rungs.
    pub fn open_lazy(
        header_bytes: &[u8],
        updated_table_meta_bytes: Option<&[u8]>,
        store: Arc<dyn ResolverShardStore>,
        manifests: &devmap_extract::ProjectManifests,
    ) -> Result<Self, String> {
        let mut cursor = header_bytes;
        bincodec::verify_sidecar_header(&mut cursor, RESOLVER_INDEX_MAGIC)?;
        let mut header: ResolverGlobalHeader = bincodec::from_reader(cursor)
            .map_err(|e| format!("indexed resolver header decode failed: {e}"))?;

        if let Some(meta_bytes) = updated_table_meta_bytes {
            let meta: BTreeMap<u16, TableMeta> = bincodec::from_bytes(meta_bytes)
                .map_err(|e| format!("indexed resolver table_meta decode failed: {e}"))?;
            header.table_meta = meta;
        }

        let known_files: Vec<String> = header
            .files_by_dir
            .as_untracked()
            .values()
            .flat_map(|v| v.iter().cloned())
            .collect();

        let errors = Arc::new(LazyErrorLatch::default());
        let file_cache = Arc::new(FileShardCache::new(
            Arc::clone(&store),
            known_files,
            Arc::clone(&errors),
        ));
        let symbol_index_cache = Arc::new(SharedShardCache::new(
            TableId::SymbolIndex,
            SYMBOL_INDEX_SHARDS,
            Arc::clone(&store),
            Arc::clone(&errors),
        ));
        let type_methods_cache = Arc::new(SharedShardCache::new(
            TableId::TypeMethods,
            TYPE_METHODS_SHARDS,
            Arc::clone(&store),
            Arc::clone(&errors),
        ));
        let type_fields_cache = Arc::new(SharedShardCache::new(
            TableId::TypeFields,
            TYPE_FIELDS_SHARDS,
            Arc::clone(&store),
            Arc::clone(&errors),
        ));
        let selector_symbols_cache = Arc::new(SharedShardCache::new(
            TableId::SelectorSymbols,
            SELECTOR_SYMBOLS_SHARDS,
            Arc::clone(&store),
            Arc::clone(&errors),
        ));
        let go_package_symbols_cache = Arc::new(SharedShardCache::new(
            TableId::GoPackageSymbols,
            GO_PACKAGE_SYMBOLS_SHARDS,
            Arc::clone(&store),
            Arc::clone(&errors),
        ));
        let go_package_methods_cache = Arc::new(SharedShardCache::new(
            TableId::GoPackageMethods,
            GO_PACKAGE_METHODS_SHARDS,
            Arc::clone(&store),
            Arc::clone(&errors),
        ));

        let mut resolver = Self::new();
        let expected_fp = header.manifests_fingerprint;
        let was_built = header.fingerprints_built;
        resolver.fingerprints_built = false;
        resolver.index_project_manifests(manifests);
        if resolver.manifests_fingerprint != expected_fp {
            return Err("project manifests changed since indexed resolver state".to_string());
        }
        if resolver.go_modules.is_empty() {
            if let Some(prefix) = header.synthetic_go_module_prefix.clone() {
                resolver.go_modules.replace(vec![devmap_extract::GoModule {
                    prefix,
                    dir: String::new(),
                    replaces: Vec::new(),
                }]);
            }
        }
        resolver.synthetic_go_module_prefix = header.synthetic_go_module_prefix;
        resolver.max_indexed_path_depth = header.max_indexed_path_depth;
        resolver.rust_slice_impl_types = header.rust_slice_impl_types;
        resolver.reexport_glob_cutoff = header.reexport_glob_cutoff;
        resolver.table_meta = header.table_meta;

        // Populate Category C global/small tables.
        resolver.entry_names = header.entry_names;
        resolver.files_by_dir = header.files_by_dir;
        resolver.py_files_by_name = header.py_files_by_name;
        resolver.unique_basename = header.unique_basename;
        resolver.rust_crate_roots = header.rust_crate_roots;
        resolver.rust_crate_dep_roots = header.rust_crate_dep_roots;
        resolver.rust_declared_roots = header.rust_declared_roots;
        resolver.rust_declared_libs = header.rust_declared_libs;
        resolver.py_package_parents = header.py_package_parents;
        resolver.reexport_chains = header.reexport_chains;
        resolver.ts_export_graph = header.ts_export_graph;
        resolver.rust_restricted_reexports = header.rust_restricted_reexports;
        resolver.rust_restricted_module_globs = header.rust_restricted_module_globs;
        resolver.rust_glob_collisions = header.rust_glob_collisions;
        resolver.rust_restricted_claims = header.rust_restricted_claims;
        resolver.rust_demoted_chains = header.rust_demoted_chains;
        resolver.rust_module_globs = header.rust_module_globs;
        resolver.rust_opaque_publishers = header.rust_opaque_publishers;
        resolver.rust_crate_macros = header.rust_crate_macros;
        resolver.rust_glob_names = header.rust_glob_names;
        resolver.rust_module_graph = header.rust_module_graph;
        resolver.rust_scope_globs = header.rust_scope_globs;
        resolver.rust_scope_named = header.rust_scope_named;
        resolver.default_exports = header.default_exports;
        resolver.supertypes = header.supertypes;
        resolver.subtypes = header.subtypes;
        resolver.ruby_mixin_includers = header.ruby_mixin_includers;
        resolver.python_dynamic_all = header.python_dynamic_all;
        resolver.star_export_files = header.star_export_files;
        resolver.structural_types = header.structural_types;
        resolver.structural_aliases_by_name = header.structural_aliases_by_name;
        resolver.svelte_store_types = header.svelte_store_types;
        resolver.svelte_store_types_by_name = header.svelte_store_types_by_name;
        resolver.rust_declared_method_names = header.rust_declared_method_names;
        resolver.go_package_member_vetoes = header.go_package_member_vetoes;
        resolver.go_package_dirs_unvouched = header.go_package_dirs_unvouched;
        resolver.declaration_loss_scopes = header.declaration_loss_scopes;
        resolver.go_constrained_files = header.go_constrained_files;
        resolver.go_model = header.go_model;
        resolver.go_model.rehydrate_caches();
        resolver.swift_type_aliases = header.swift_type_aliases;
        resolver.swift_type_header_mentions = header.swift_type_header_mentions;
        resolver.jvm_package_symbols = header.jvm_package_symbols;
        resolver.jvm_unsure_packages = header.jvm_unsure_packages;
        resolver.jvm_decl_by_fqn = header.jvm_decl_by_fqn;
        resolver.jvm_decl_rows = header.jvm_decl_rows;
        resolver.jvm_decl_index = header.jvm_decl_index;
        resolver.jvm_file_types = header.jvm_file_types;
        resolver.jvm_known_packages = header.jvm_known_packages;
        resolver.jvm_local_decls = header.jvm_local_decls;
        resolver.jvm_heritage = header.jvm_heritage;
        resolver.jvm_qualified_types = header.jvm_qualified_types;
        resolver.jvm_imports = header.jvm_imports;
        resolver.jvm_type_params = header.jvm_type_params;
        resolver.jvm_ctor_type_spans = header.jvm_ctor_type_spans;
        resolver.jvm_pre_qualifier_files = header.jvm_pre_qualifier_files;
        resolver.jvm_pre_qualifier_adjacent = header.jvm_pre_qualifier_adjacent;
        resolver.jvm_files_with_java_facts = header.jvm_files_with_java_facts;
        resolver.jvm_static_receiver_sites = header.jvm_static_receiver_sites;
        resolver.jvm_members = header.jvm_members;
        resolver.swift_module_files = header.swift_module_files;
        resolver.swift_module_symbols = header.swift_module_symbols;
        resolver.rust_aliased_names = header.rust_aliased_names;
        resolver.rust_deref_targets = header.rust_deref_targets;
        resolver.rust_blanket_methods = header.rust_blanket_methods;
        resolver.cpp_index = header.cpp_index;
        resolver.csharp_index = header.csharp_index;
        resolver.php_index = header.php_index;

        let tlen = |table: TableId| -> usize {
            resolver
                .table_meta
                .get(&(table as u16))
                .map_or(0, |m| m.len)
        };

        // Attach Category A per-file lazy shard backing.
        macro_rules! attach_file_map {
            ($field:ident, $mode:expr, $known:expr) => {
                let len = tlen(resolver.$field.table_id());
                resolver.$field.attach_lazy(
                    LazyMapBacking::File {
                        cache: Arc::clone(&file_cache),
                        mode: $mode,
                        select: |s| &s.$field,
                        known_files_membership: $known,
                    },
                    len,
                );
            };
        }
        macro_rules! attach_file_set {
            ($field:ident, $mode:expr) => {
                let len = tlen(resolver.$field.table_id());
                resolver.$field.attach_lazy(
                    LazySetBacking::File {
                        cache: Arc::clone(&file_cache),
                        mode: $mode,
                        select: |s| &s.$field,
                    },
                    len,
                );
            };
        }

        attach_file_map!(file_symbols, FileKeyMode::DirectOrTuple, true);
        attach_file_map!(path_module_bindings, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(py_search_dirs, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(rust_site_scope, FileKeyMode::DirectOrTuple, false);
        attach_file_set!(rust_impl_row_files, FileKeyMode::DirectOrTuple);
        attach_file_map!(import_bindings, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(cstyle_included_files, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(external_imports, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(unindexed_local_imports, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(external_module_roots, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(local_module_roots, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(rust_cargo_external_roots, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(python_import_binds, FileKeyMode::DirectOrTuple, false);
        attach_file_set!(py_facts_extracted, FileKeyMode::DirectOrTuple);
        attach_file_map!(js_objects, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(go_package_by_file, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(swift_module_by_file, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(jvm_package_by_file, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(rust_crate_of_file, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(rust_inline_modules, FileKeyMode::DirectOrTuple, false);
        attach_file_set!(inert_values, FileKeyMode::DoubleColonPrefix);

        attach_file_map!(receiver_types, FileKeyMode::ColonPrefix, false);
        attach_file_map!(scoped_receiver_types, FileKeyMode::ColonPrefix, false);
        attach_file_set!(poisoned_receiver_keys, FileKeyMode::ColonPrefix);
        attach_file_map!(declared_types, FileKeyMode::ColonPrefix, false);
        attach_file_map!(field_initializers, FileKeyMode::ColonPrefix, false);

        attach_file_map!(rust_signatures, FileKeyMode::DirectOrTuple, false);
        attach_file_set!(unexported_symbols, FileKeyMode::DirectOrTuple);
        attach_file_set!(shared_identities, FileKeyMode::DirectOrTuple);
        attach_file_map!(return_types, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(qualified_names, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(symbol_parents, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(scope_children, FileKeyMode::DirectOrTuple, false);
        attach_file_set!(scope_locals, FileKeyMode::DirectOrTuple);
        attach_file_set!(uppercase_local_names, FileKeyMode::DirectOrTuple);
        attach_file_map!(value_imports, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(module_value_types, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(module_value_members, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(module_value_factories, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(rust_import_targets, FileKeyMode::DirectOrTuple, false);
        attach_file_set!(rust_cfg_bodies, FileKeyMode::DirectOrTuple);
        attach_file_map!(rust_method_impls, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(rust_local_bindings, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(svelte_store_bindings, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(svelte_store_factories, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(python_bases, FileKeyMode::DirectOrTuple, false);
        attach_file_set!(python_decorated, FileKeyMode::DirectOrTuple);
        attach_file_map!(python_class_enclosers, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(
            python_scoped_import_bindings,
            FileKeyMode::DirectOrTuple,
            false
        );
        attach_file_set!(python_ambiguous_scoped_imports, FileKeyMode::DirectOrTuple);
        attach_file_set!(py_local_rebindings, FileKeyMode::DirectOrTuple);
        attach_file_set!(py_multi_bound_locals, FileKeyMode::DirectOrTuple);
        attach_file_set!(py_callable_params, FileKeyMode::DirectOrTuple);
        attach_file_map!(py_attr_assigns, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(py_tuple_unpacks, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(py_return_shapes, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(py_fixtures, FileKeyMode::DirectOrTuple, false);
        attach_file_set!(py_fixture_functions, FileKeyMode::DirectOrTuple);
        attach_file_map!(py_parametrized_params, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(kotlin_fn_facts, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(kotlin_binding_type_args, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(cpp_template_fn_facts, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(cpp_binding_type_args, FileKeyMode::DirectOrTuple, false);
        attach_file_map!(
            swift_unassigned_type_mentions,
            FileKeyMode::DirectOrTuple,
            false
        );

        // Attach Category B shared-table lazy shard backing.
        let len = tlen(TableId::SymbolIndex);
        resolver.symbol_index.attach_lazy(
            LazyMapBacking::Shared {
                cache: Arc::clone(&symbol_index_cache),
                mode: SharedShardMode::ByBucket(SYMBOL_INDEX_SHARDS),
            },
            len,
        );
        let len = tlen(TableId::TypeMethods);
        resolver.type_methods.attach_lazy(
            LazyMapBacking::Shared {
                cache: Arc::clone(&type_methods_cache),
                mode: SharedShardMode::ByTypeGroup(TYPE_METHODS_SHARDS),
            },
            len,
        );
        let len = tlen(TableId::TypeFields);
        resolver.type_fields.attach_lazy(
            LazyMapBacking::Shared {
                cache: Arc::clone(&type_fields_cache),
                mode: SharedShardMode::ByTypeGroup(TYPE_FIELDS_SHARDS),
            },
            len,
        );
        let len = tlen(TableId::SelectorSymbols);
        resolver.selector_symbols.attach_lazy(
            LazyMapBacking::Shared {
                cache: Arc::clone(&selector_symbols_cache),
                mode: SharedShardMode::ByBucket(SELECTOR_SYMBOLS_SHARDS),
            },
            len,
        );
        let len = tlen(TableId::GoPackageSymbols);
        resolver.go_package_symbols.attach_lazy(
            LazyMapBacking::Shared {
                cache: Arc::clone(&go_package_symbols_cache),
                mode: SharedShardMode::ByBucket(GO_PACKAGE_SYMBOLS_SHARDS),
            },
            len,
        );
        let len = tlen(TableId::GoPackageMethods);
        resolver.go_package_methods.attach_lazy(
            LazyMapBacking::Shared {
                cache: Arc::clone(&go_package_methods_cache),
                mode: SharedShardMode::ByBucket(GO_PACKAGE_METHODS_SHARDS),
            },
            len,
        );

        resolver.fingerprints_built = was_built;
        resolver.disabled_rungs = Self::rungs_disabled_by_env();
        if !resolver.disabled_rungs.is_empty() {
            return Err("disabled rungs active; indexed resolver state cannot be used".to_string());
        }

        resolver.lazy_runtime = Some(LazyResolverRuntime {
            store,
            file_cache,
            symbol_index_cache,
            type_methods_cache,
            type_fields_cache,
            selector_symbols_cache,
            go_package_symbols_cache,
            go_package_methods_cache,
            hydrated_bucket_shards: HashSet::new(),
            dirty_files: BTreeSet::new(),
            dirty_shared: BTreeSet::new(),
            dirty_bucket_shards: BTreeSet::new(),
            pass2_universe: header.pass2_universe,
            rust_file_glob_specifiers: header.rust_file_glob_specifiers,
            errors,
        });

        Ok(resolver)
    }

    /// Export ONLY the shards mutated by [`Self::update_extractions_delta`] for
    /// bounded transactional upsert into `resolver-state.sqlite`.
    pub fn take_dirty_shard_patch(
        &mut self,
        resolver_mutated: bool,
    ) -> Result<ResolverDeltaPatch, String> {
        if !resolver_mutated {
            if let Some(rt) = self.lazy_runtime.as_mut() {
                rt.dirty_files.clear();
                rt.dirty_shared.clear();
                rt.dirty_bucket_shards.clear();
            }
            return Ok(ResolverDeltaPatch {
                updated_table_meta_bytes: None,
                file_shards: Vec::new(),
                shared_shards: Vec::new(),
                bucket_shards: Vec::new(),
            });
        }
        let Some(rt) = self.lazy_runtime.as_mut() else {
            return Err("take_dirty_shard_patch called on non-lazy resolver".to_string());
        };
        let dirty_files = std::mem::take(&mut rt.dirty_files);
        let dirty_shared = std::mem::take(&mut rt.dirty_shared);
        let dirty_bucket_shards = std::mem::take(&mut rt.dirty_bucket_shards);

        let mut file_shards = Vec::with_capacity(dirty_files.len());
        for file in &dirty_files {
            let digest = self
                .file_surface_digests
                .get(file)
                .cloned()
                .unwrap_or_default();
            let digest_bytes = encode_bincode(&digest)?;
            let shard = self.collect_single_file_shard(file);
            let shard_bytes = encode_bincode(&shard)?;
            file_shards.push((file.clone(), digest_bytes, shard_bytes));
        }

        // One walk of each table for all of its dirty shards, and one of the
        // fingerprints for all of theirs.
        let mut dirty_by_table: BTreeMap<u16, Vec<u16>> = BTreeMap::new();
        for (table_u16, sid) in dirty_shared {
            dirty_by_table.entry(table_u16).or_default().push(sid);
        }
        let mut shared_shards = Vec::new();
        for (table_u16, sids) in dirty_by_table {
            let encoded = match table_u16 {
                x if x == TableId::SymbolIndex as u16 => export_shared_shards(
                    &self.symbol_index,
                    SharedShardMode::ByBucket(SYMBOL_INDEX_SHARDS),
                    &sids,
                )?,
                x if x == TableId::TypeMethods as u16 => export_shared_shards(
                    &self.type_methods,
                    SharedShardMode::ByTypeGroup(TYPE_METHODS_SHARDS),
                    &sids,
                )?,
                x if x == TableId::TypeFields as u16 => export_shared_shards(
                    &self.type_fields,
                    SharedShardMode::ByTypeGroup(TYPE_FIELDS_SHARDS),
                    &sids,
                )?,
                x if x == TableId::SelectorSymbols as u16 => export_shared_shards(
                    &self.selector_symbols,
                    SharedShardMode::ByBucket(SELECTOR_SYMBOLS_SHARDS),
                    &sids,
                )?,
                x if x == TableId::GoPackageSymbols as u16 => export_shared_shards(
                    &self.go_package_symbols,
                    SharedShardMode::ByBucket(GO_PACKAGE_SYMBOLS_SHARDS),
                    &sids,
                )?,
                x if x == TableId::GoPackageMethods as u16 => export_shared_shards(
                    &self.go_package_methods,
                    SharedShardMode::ByBucket(GO_PACKAGE_METHODS_SHARDS),
                    &sids,
                )?,
                _ => continue,
            };
            shared_shards.extend(
                sids.into_iter()
                    .zip(encoded)
                    .map(|(sid, bytes)| (table_u16, sid, bytes)),
            );
        }

        let mut dirty_buckets: BTreeMap<u16, Vec<(u64, u64)>> = dirty_bucket_shards
            .into_iter()
            .map(|sid| (sid, Vec::new()))
            .collect();
        if !dirty_buckets.is_empty() {
            for (&bid, &fp) in self.bucket_fingerprints.iter() {
                if let Some(entries) = dirty_buckets.get_mut(&shard_bucket_id(bid)) {
                    entries.push((bid, fp));
                }
            }
        }
        let mut bucket_shards = Vec::with_capacity(dirty_buckets.len());
        for (sid, mut entries) in dirty_buckets {
            if entries.is_empty() {
                bucket_shards.push((sid, None));
            } else {
                entries.sort_unstable_by_key(|&(bid, _)| bid);
                bucket_shards.push((sid, Some(encode_bucket_shard(sid, &entries))));
            }
        }

        let updated_table_meta_bytes = Some(encode_bincode(&self.table_meta)?);

        Ok(ResolverDeltaPatch {
            updated_table_meta_bytes,
            file_shards,
            shared_shards,
            bucket_shards,
        })
    }
}

#[cfg(all(test, feature = "parse"))]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::sync::RwLock;

    struct InMemoryShardStore {
        file_digests: RwLock<BTreeMap<String, Vec<u8>>>,
        file_shards: RwLock<BTreeMap<String, Vec<u8>>>,
        shared_shards: RwLock<BTreeMap<(u16, u16), Vec<u8>>>,
        bucket_shards: RwLock<BTreeMap<u16, Vec<u8>>>,
        bytes_read: AtomicU64,
    }

    impl InMemoryShardStore {
        fn from_exported(exp: &ResolverExportedShards) -> Self {
            let mut file_digests = BTreeMap::new();
            let mut file_shards = BTreeMap::new();
            for (p, d, s) in &exp.file_shards {
                file_digests.insert(p.clone(), d.clone());
                file_shards.insert(p.clone(), s.clone());
            }
            let mut shared_shards = BTreeMap::new();
            for (t, sid, b) in &exp.shared_shards {
                shared_shards.insert((*t, *sid), b.clone());
            }
            let mut bucket_shards = BTreeMap::new();
            for (sid, b) in &exp.bucket_shards {
                bucket_shards.insert(*sid, b.clone());
            }
            Self {
                file_digests: RwLock::new(file_digests),
                file_shards: RwLock::new(file_shards),
                shared_shards: RwLock::new(shared_shards),
                bucket_shards: RwLock::new(bucket_shards),
                bytes_read: AtomicU64::new(0),
            }
        }

        fn apply_patch(&self, patch: &ResolverDeltaPatch) {
            let mut fd = self.file_digests.write().unwrap();
            let mut fs = self.file_shards.write().unwrap();
            for (p, d, s) in &patch.file_shards {
                fd.insert(p.clone(), d.clone());
                fs.insert(p.clone(), s.clone());
            }
            let mut ss = self.shared_shards.write().unwrap();
            for (t, sid, bytes) in &patch.shared_shards {
                match bytes {
                    Some(b) => {
                        ss.insert((*t, *sid), b.clone());
                    }
                    None => {
                        ss.remove(&(*t, *sid));
                    }
                }
            }
            let mut bs = self.bucket_shards.write().unwrap();
            for (sid, bytes) in &patch.bucket_shards {
                match bytes {
                    Some(b) => {
                        bs.insert(*sid, b.clone());
                    }
                    None => {
                        bs.remove(sid);
                    }
                }
            }
        }
    }

    impl ResolverShardStore for InMemoryShardStore {
        fn load_file_surface_digest(&self, file_path: &str) -> Result<Option<Vec<u8>>, String> {
            let guard = self.file_digests.read().unwrap();
            Ok(guard.get(file_path).cloned().inspect(|b| {
                self.bytes_read.fetch_add(b.len() as u64, Ordering::Relaxed);
            }))
        }

        fn load_file_shard(&self, file_path: &str) -> Result<Option<Vec<u8>>, String> {
            let guard = self.file_shards.read().unwrap();
            Ok(guard.get(file_path).cloned().inspect(|b| {
                self.bytes_read.fetch_add(b.len() as u64, Ordering::Relaxed);
            }))
        }

        fn load_shared_shard(
            &self,
            table_id: u16,
            shard_id: u16,
        ) -> Result<Option<Vec<u8>>, String> {
            let guard = self.shared_shards.read().unwrap();
            Ok(guard.get(&(table_id, shard_id)).cloned().inspect(|b| {
                self.bytes_read.fetch_add(b.len() as u64, Ordering::Relaxed);
            }))
        }

        fn load_bucket_shard(&self, shard_id: u16) -> Result<Option<Vec<u8>>, String> {
            let guard = self.bucket_shards.read().unwrap();
            Ok(guard.get(&shard_id).cloned().inspect(|b| {
                self.bytes_read.fetch_add(b.len() as u64, Ordering::Relaxed);
            }))
        }

        fn bytes_read(&self) -> u64 {
            self.bytes_read.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn lazy_resolver_roundtrip_and_two_step_delta_matches_cold() {
        let manifests = devmap_extract::ProjectManifests::default();
        let initial = vec![
            devmap_extract::extract_file("a.ts", "export function helper() { return 1; }\n"),
            devmap_extract::extract_file(
                "b.ts",
                "import { helper } from './a';\nexport function run() { return helper(); }\n",
            ),
            devmap_extract::extract_file(
                "lib.rs",
                "pub fn add(a: i32, b: i32) -> i32 { a + b }\npub fn use_add() -> i32 { add(1, 2) }\n",
            ),
            devmap_extract::extract_file(
                "mod.py",
                "def compute(x):\n    return x + 1\n\ndef caller():\n    return compute(2)\n",
            ),
            devmap_extract::extract_file(
                "main.go",
                "package main\nfunc work() int { return 1 }\nfunc main() { _ = work() }\n",
            ),
        ];

        let mut cold_v1 = Resolver::new();
        cold_v1.index_project_manifests(&manifests);
        cold_v1.index_extractions(&initial);
        let cold_v1_reuse = cold_v1
            .resolve_all_with_limits_reusing(
                &initial,
                crate::ResolutionLimits::default(),
                Default::default(),
            )
            .expect("cold v1 resolve");
        let mut state = crate::resolver::ResolutionStateSnapshot::from_full_resolve(
            &initial,
            cold_v1_reuse.result.edges,
            cold_v1_reuse.result.unresolved,
            cold_v1_reuse.file_index_deps,
            cold_v1_reuse.budget,
        );

        let exported = cold_v1.export_indexed_shards().expect("export shards");
        let store = Arc::new(InMemoryShardStore::from_exported(&exported));

        // Step 1: edit b.ts and lib.rs lazily.
        let mut lazy1 = Resolver::open_lazy(
            &exported.header_bytes,
            None,
            Arc::clone(&store) as Arc<dyn ResolverShardStore>,
            &manifests,
        )
        .expect("open lazy 1");
        assert_eq!(lazy1.indexed_file_count(), initial.len());
        assert!(lazy1.has_indexed_file("b.ts"));
        assert!(!lazy1.has_indexed_file("missing.ts"));

        let edited_b = devmap_extract::extract_file(
            "b.ts",
            "import { helper } from './a';\nfunction localOnly() { return 42; }\nexport function run() { return helper() + localOnly(); }\n",
        );
        let edited_rs = devmap_extract::extract_file(
            "lib.rs",
            "pub fn add(a: i32, b: i32) -> i32 { a + b + 1 }\npub fn use_add() -> i32 { add(3, 4) }\n",
        );
        let changed1 = vec![edited_b.clone(), edited_rs.clone()];
        let prior1 = vec![initial[1].clone(), initial[2].clone()];
        let (mutated1, resolver_mutated1) =
            match lazy1.update_extractions_delta(&changed1, &prior1, &[]) {
                crate::resolver::DeltaIndexOutcome::Applied {
                    mutated_buckets,
                    resolver_mutated,
                    ..
                } => (mutated_buckets, resolver_mutated),
                crate::resolver::DeltaIndexOutcome::FallbackRequired(r) => {
                    panic!("unexpected fallback 1: {r}")
                }
            };
        let corpus_v2 = vec![
            initial[0].clone(),
            edited_b.clone(),
            edited_rs.clone(),
            initial[3].clone(),
            initial[4].clone(),
        ];
        let changed1_set: BTreeSet<String> = changed1.iter().map(|e| e.file_path.clone()).collect();
        let inv1_paths = state.invalidated_files(&mutated1, &changed1_set);
        let inv1: Vec<_> = corpus_v2
            .iter()
            .filter(|e| inv1_paths.contains(&e.file_path))
            .cloned()
            .collect();
        lazy1
            .resolve_delta_with_limits(
                &changed1,
                &inv1,
                &[],
                &mut state,
                crate::ResolutionLimits::default(),
            )
            .expect("delta resolve 1");
        let patch1 = lazy1
            .take_dirty_shard_patch(resolver_mutated1)
            .expect("take patch 1");
        store.apply_patch(&patch1);

        let mut cold_v2 = Resolver::new();
        cold_v2.index_project_manifests(&manifests);
        cold_v2.index_extractions(&corpus_v2);
        assert_eq!(
            lazy1.bucket_fingerprints_sorted(),
            cold_v2.bucket_fingerprints_sorted(),
            "step 1 lazy fingerprints must match cold v2 bit-for-bit"
        );

        // Step 2: reopen lazily from patched store, edit mod.py and main.go.
        let mut lazy2 = Resolver::open_lazy(
            &exported.header_bytes,
            patch1.updated_table_meta_bytes.as_deref(),
            Arc::clone(&store) as Arc<dyn ResolverShardStore>,
            &manifests,
        )
        .expect("open lazy 2");
        let edited_py = devmap_extract::extract_file(
            "mod.py",
            "def compute(x):\n    return x + 9\n\ndef caller():\n    return compute(7)\n",
        );
        let edited_go = devmap_extract::extract_file(
            "main.go",
            "package main\nfunc work() int { return 9 }\nfunc main() { _ = work() }\n",
        );
        let changed2 = vec![edited_py.clone(), edited_go.clone()];
        let prior2 = vec![initial[3].clone(), initial[4].clone()];
        let mutated2 = match lazy2.update_extractions_delta(&changed2, &prior2, &[]) {
            crate::resolver::DeltaIndexOutcome::Applied {
                mutated_buckets, ..
            } => mutated_buckets,
            crate::resolver::DeltaIndexOutcome::FallbackRequired(r) => {
                panic!("unexpected fallback 2: {r}")
            }
        };
        let corpus_v3 = vec![
            initial[0].clone(),
            edited_b,
            edited_rs,
            edited_py,
            edited_go,
        ];
        let changed2_set: BTreeSet<String> = changed2.iter().map(|e| e.file_path.clone()).collect();
        let inv2_paths = state.invalidated_files(&mutated2, &changed2_set);
        let inv2: Vec<_> = corpus_v3
            .iter()
            .filter(|e| inv2_paths.contains(&e.file_path))
            .cloned()
            .collect();
        lazy2
            .resolve_delta_with_limits(
                &changed2,
                &inv2,
                &[],
                &mut state,
                crate::ResolutionLimits::default(),
            )
            .expect("delta resolve 2");

        let mut cold_v3 = Resolver::new();
        cold_v3.index_project_manifests(&manifests);
        cold_v3.index_extractions(&corpus_v3);
        let cold_v3_res = cold_v3
            .resolve_all_with_limits(&corpus_v3, crate::ResolutionLimits::default())
            .expect("cold v3 resolve");
        let lazy_v3_res = state.into_resolution_result(&lazy2);

        assert_eq!(
            lazy2.bucket_fingerprints_sorted(),
            cold_v3.bucket_fingerprints_sorted(),
            "step 2 lazy fingerprints must match cold v3 bit-for-bit"
        );
        assert_eq!(
            serde_json::to_string(&lazy_v3_res.edges).unwrap(),
            serde_json::to_string(&cold_v3_res.edges).unwrap(),
            "lazy 2-step edges must match cold v3 bit-for-bit"
        );
        assert_eq!(
            serde_json::to_string(&lazy_v3_res.unresolved).unwrap(),
            serde_json::to_string(&cold_v3_res.unresolved).unwrap(),
            "lazy 2-step unresolved must match cold v3 bit-for-bit"
        );
    }
}
