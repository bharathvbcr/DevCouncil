//! Thread-local dependency tracking and deterministic per-bucket fingerprinting
//! for per-file resolution reuse.
//!
//! During [`Resolver::resolve_pass`], each file's resolution runs inside a
//! [`DepRecordGuard`] on its own rayon worker thread (zero lock contention).
//! Every lookup on a [`TrackedMap`], [`TrackedSet`], [`TrackedVec`], or
//! [`TrackedValue`] records the queried bucket ID into the active thread-local
//! recorder — including misses, so a key that is later added invalidates any
//! file that previously observed its absence.
//!
//! After [`Resolver::index_extractions`] finishes populating all tables,
//! [`Resolver::refresh_bucket_fingerprints`] computes a deterministic 64-bit
//! fingerprint for every populated bucket (and whole-table bucket). Absent
//! buckets have fingerprint [`ABSENT_FINGERPRINT`] (`0`), and populated
//! buckets are guaranteed non-zero.

use std::borrow::Borrow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::ops::RangeBounds;
use std::sync::Arc;

use devmap_extract::model::SymbolKind;
use serde::{Deserialize, Serialize};

use crate::model::LangFamily;

/// Fingerprint reserved for a queried bucket that is absent from the index.
pub(super) const ABSENT_FINGERPRINT: u64 = 0;

/// Fingerprint for a present entry in a [`TrackedSet`].
const PRESENT_FINGERPRINT: u64 = 1;

/// Deterministic 64-bit hasher (FNV-1a with SplitMix64 avalanche finalizer).
///
/// Unlike `std::collections::hash_map::DefaultHasher`, this produces identical
/// outputs across processes, architectures, and Rust releases.
pub(super) struct DetHasher {
    state: u64,
}

impl Default for DetHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl DetHasher {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    pub(super) const fn new() -> Self {
        Self {
            state: Self::OFFSET_BASIS,
        }
    }

    pub(super) fn finish_non_zero(&self) -> u64 {
        non_zero(self.finish())
    }
}

impl Hasher for DetHasher {
    fn finish(&self) -> u64 {
        splitmix64(self.state)
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.state;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(Self::PRIME);
        }
        self.state = h;
    }
}

impl fmt::Write for DetHasher {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_usize(s.len());
        self.write(s.as_bytes());
        Ok(())
    }
}

#[inline]
pub(super) const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline]
pub(super) const fn non_zero(h: u64) -> u64 {
    if h == ABSENT_FINGERPRINT {
        1
    } else {
        h
    }
}

/// Combine two fingerprints when two distinct keys happen to share a bucket ID
/// (or when folding order-independent entries).
#[inline]
pub(super) const fn combine_fingerprints(a: u64, b: u64) -> u64 {
    non_zero(splitmix64(a).wrapping_add(splitmix64(b)))
}

/// Fast identity hasher for pre-hashed `u64` bucket IDs.
#[derive(Default)]
pub(super) struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3) ^ u64::from(b);
        }
    }

    fn write_u64(&mut self, i: u64) {
        self.0 = i;
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

pub(super) type BucketSet = HashSet<u64, BuildHasherDefault<IdentityHasher>>;
pub(super) type BucketMap = HashMap<u64, u64, BuildHasherDefault<IdentityHasher>>;

thread_local! {
    static RECORDER_STACK: RefCell<Vec<BucketSet>> = const { RefCell::new(Vec::new()) };
}

/// RAII guard that pushes a fresh thread-local dependency bucket set onto the
/// current thread's recorder stack and pops it on drop.
pub(super) struct DepRecordGuard {
    active: bool,
}

impl DepRecordGuard {
    pub(super) fn push() -> Self {
        RECORDER_STACK.with(|stack| {
            stack.borrow_mut().push(BucketSet::default());
        });
        Self { active: true }
    }

    /// Pop the active frame, propagate its recorded buckets into any enclosing
    /// frame on the same thread, and return the sorted, deduplicated bucket IDs
    /// recorded since [`Self::push`].
    pub(super) fn finish_sorted(mut self) -> Vec<u64> {
        self.active = false;
        let set = RECORDER_STACK.with(|stack| {
            let mut stack = stack.borrow_mut();
            let popped = stack.pop().unwrap_or_default();
            if let Some(parent) = stack.last_mut() {
                parent.extend(popped.iter().copied());
            }
            popped
        });
        let mut ids: Vec<u64> = set.into_iter().collect();
        ids.sort_unstable();
        ids
    }
}

impl Drop for DepRecordGuard {
    fn drop(&mut self) {
        if self.active {
            RECORDER_STACK.with(|stack| {
                let _ = stack.borrow_mut().pop();
            });
        }
    }
}

/// Record a single bucket ID into the active thread-local recorder, if any.
#[inline]
pub(super) fn record_bucket(id: u64) {
    RECORDER_STACK.with(|stack| {
        if let Some(top) = stack.borrow_mut().last_mut() {
            top.insert(id);
        }
    });
}

/// Replay a slice of previously captured bucket IDs into the active
/// thread-local recorder (used on shared cache hits).
#[inline]
pub(super) fn record_buckets(ids: &[u64]) {
    if ids.is_empty() {
        return;
    }
    RECORDER_STACK.with(|stack| {
        if let Some(top) = stack.borrow_mut().last_mut() {
            top.extend(ids.iter().copied());
        }
    });
}

/// Unique identifier for every tracked index table in [`super::Resolver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u16)]
pub(super) enum TableId {
    SymbolIndex = 1,
    FileSymbols = 2,
    SelectorSymbols = 3,
    EntryNames = 4,
    FilesByDir = 5,
    PyFilesByName = 6,
    PathModuleBindings = 7,
    PySearchDirs = 8,
    RustCrateRoots = 9,
    RustManifestCrates = 10,
    RustDeclaredRoots = 11,
    RustDeclaredLibs = 12,
    PythonManifestRoots = 13,
    PyPackageParents = 14,
    SwiftTargets = 15,
    RustSignatures = 16,
    UnexportedSymbols = 17,
    ReexportChains = 18,
    ReexportGlobCutoff = 19,
    RustRestrictedReexports = 20,
    RustRestrictedModuleGlobs = 21,
    RustGlobCollisions = 22,
    RustRestrictedClaims = 23,
    RustDemotedChains = 24,
    RustModuleGlobs = 25,
    RustOpaquePublishers = 26,
    RustCrateMacros = 27,
    RustCrateOfFile = 28,
    RustGlobNames = 29,
    RustScopeGlobs = 30,
    RustScopeNamed = 31,
    DefaultExports = 32,
    ReceiverTypes = 33,
    ScopedReceiverTypes = 34,
    PoisonedReceiverKeys = 35,
    TypeMethods = 36,
    Supertypes = 37,
    PythonBases = 38,
    PythonImportBinds = 39,
    PythonDecorated = 40,
    PythonClassEnclosers = 41,
    PythonDynamicAll = 42,
    PythonScopedImportBindings = 43,
    PythonAmbiguousScopedImports = 44,
    Subtypes = 45,
    ImportBindings = 46,
    CstyleIncludedFiles = 47,
    ValueImports = 48,
    ModuleValueTypes = 49,
    InertValues = 50,
    StarExportFiles = 51,
    ModuleValueMembers = 52,
    JsObjects = 53,
    ReturnTypes = 54,
    ModuleValueFactories = 55,
    DeclaredTypes = 56,
    ExternalImports = 57,
    UnindexedLocalImports = 58,
    ExternalModuleRoots = 59,
    LocalModuleRoots = 60,
    QualifiedNames = 61,
    SharedIdentities = 62,
    SymbolParents = 63,
    ScopeChildren = 64,
    GoModules = 65,
    TsProjects = 66,
    TsWorkspaces = 67,
    GoPackageByFile = 68,
    GoPackageSymbols = 69,
    GoPackageMethods = 70,
    GoPackageMemberVetoes = 71,
    GoPackageDirsUnvouched = 72,
    DeclarationLossScopes = 73,
    GoConstrainedFiles = 74,
    SwiftModuleByFile = 75,
    JvmPackageByFile = 76,
    SwiftTypeAliases = 77,
    SwiftUnassignedTypeMentions = 78,
    SwiftTypeHeaderMentions = 79,
    JvmPackageSymbols = 80,
    JvmUnsurePackages = 81,
    JvmTables = 82,
    FieldInitializers = 83,
    GradleModuleDirs = 84,
    SwiftModuleFiles = 85,
    SwiftModuleSymbols = 86,
    ScopeLocals = 87,
    RustInlineModules = 88,
    RustSiteScope = 89,
    RustImportTargets = 90,
    RustCfgBodies = 91,
    RustInterimFiles = 92,
    RustMethodImpls = 93,
    RustImplRowFiles = 94,
    RustAliasedNames = 95,
    UppercaseLocalNames = 96,
    RustDerefTargets = 97,
    RustBlanketMethods = 98,
    MaxIndexedPathDepth = 99,
    UniqueBasename = 100,
    // Sub-index tables
    GoModelPkgs = 101,
    GoModelImports = 102,
    GoModelDotImporters = 103,
    GoModelIncompleteDirs = 104,
    RustModuleGraphInstances = 105,
    RustModuleGraphCrateIdByRoot = 106,
    RustModuleGraphCrateModuleMap = 107,
    RustModuleGraphInlineModuleMap = 108,
    RustModuleGraphCrateSetOf = 109,
    CppKnownNamespaces = 110,
    CppInlineNamespaces = 111,
    CppNsSymbols = 112,
    CppAnonSymbols = 113,
    CppNsTypeMembers = 114,
    CppTypeNames = 115,
    CppTypeIdentities = 116,
    CSharpKnownNamespaces = 117,
    CSharpNsTypes = 118,
    CSharpTypeByFqn = 119,
    CSharpTypeMembers = 120,
    CSharpProjectGlobalUsings = 121,
    RustCrateDepRoots = 122,
    PyFactsExtracted = 123,
    PyLocalRebindings = 124,
    PyMultiBoundLocals = 125,
    PyCallableParams = 126,
    PyAttrAssigns = 127,
    PyTupleUnpacks = 128,
    PyReturnShapes = 129,
    PyFixtures = 130,
    PyFixtureFunctions = 131,
    PyParametrizedParams = 132,
    KotlinFnFacts = 133,
    KotlinBindingTypeArgs = 134,
    CSharpFileProjectRoot = 135,
    CSharpProjects = 136,
    RubyMixinIncluders = 137,
    ComposerManifests = 138,
    PhpKnownNamespaces = 139,
    PhpFqnSymbols = 140,
    PhpFqnTypes = 141,
    PhpFqnFunctions = 142,
    PhpTypeMembers = 143,
    TypeFields = 144,
    Contracts = 145,
    CppTemplateFnFacts = 146,
    CppBindingTypeArgs = 147,
    CSharpNamespaceFiles = 148,
    SvelteStoreBindings = 149,
    SvelteStoreTypes = 150,
    SvelteStoreTypesByName = 151,
    SvelteStoreFactories = 152,
    RustSliceImplTypes = 153,
    RustCargoExternalRoots = 154,
    RustDeclaredMethodNames = 155,
    RustLocalBindings = 156,
    StructuralTypes = 157,
    StructuralAliasesByName = 158,
    TsExportGraph = 159,
}

/// Bitmask bounding per-key dependency bucket IDs to a 28-bit space
/// (`268,435,456` buckets). Collisions are already sound because
/// [`put_fingerprint`] combines fingerprints deterministically; bounding the
/// bucket space to 28 bits cuts sorted delta-varint `deps_blob` storage from
/// ~43.1 MiB to ~14.8 MiB on large corpora with negligible false-positive
/// invalidation (~1 in 268M per bucket pair).
const KEY_BUCKET_MASK: u64 = (1u64 << 28) - 1;

/// Disjoint base for whole-table dependency bucket IDs so they never collide
/// with any 28-bit per-key [`bucket_id`].
const WHOLE_BUCKET_BASE: u64 = 1u64 << 28;

#[inline]
pub(super) fn bucket_id<K: Hash + ?Sized>(table: TableId, key: &K) -> u64 {
    let mut h = DetHasher::new();
    0x01u8.hash(&mut h);
    (table as u16).hash(&mut h);
    key.hash(&mut h);
    h.finish() & KEY_BUCKET_MASK
}

#[inline]
pub(super) fn whole_bucket_id(table: TableId) -> u64 {
    WHOLE_BUCKET_BASE | (table as u64)
}

/// Insert `(bucket, fp)` into `out`, combining deterministically if `bucket`
/// was already populated (guards soundness even in the event of a 64-bit hash
/// collision).
#[inline]
pub(super) fn put_fingerprint(out: &mut BucketMap, bucket: u64, fp: u64) {
    let fp = non_zero(fp);
    out.entry(bucket)
        .and_modify(|existing| *existing = combine_fingerprints(*existing, fp))
        .or_insert(fp);
}

/// Deterministic content fingerprint for index values.
pub(super) trait Fingerprint {
    fn fingerprint(&self, h: &mut DetHasher);
}

pub(super) fn fingerprint_of<T: Fingerprint + ?Sized>(value: &T) -> u64 {
    let mut h = DetHasher::new();
    value.fingerprint(&mut h);
    h.finish_non_zero()
}

/// Fingerprint any `Debug` type whose representation is deterministic (no
/// `HashMap`/`HashSet` iteration inside its `Debug` impl).
pub(super) fn fingerprint_debug<T: fmt::Debug + ?Sized>(value: &T, h: &mut DetHasher) {
    let _ = write!(h, "{value:?}");
}

impl Fingerprint for str {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.len().hash(h);
        self.as_bytes().hash(h);
    }
}

impl Fingerprint for String {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.as_str().fingerprint(h);
    }
}

impl Fingerprint for &str {
    fn fingerprint(&self, h: &mut DetHasher) {
        (*self).fingerprint(h);
    }
}

impl Fingerprint for Arc<str> {
    fn fingerprint(&self, h: &mut DetHasher) {
        (**self).fingerprint(h);
    }
}

impl Fingerprint for bool {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.hash(h);
    }
}

impl Fingerprint for u8 {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.hash(h);
    }
}

impl Fingerprint for u32 {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.hash(h);
    }
}

impl Fingerprint for u64 {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.hash(h);
    }
}

impl Fingerprint for usize {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.hash(h);
    }
}

impl Fingerprint for SymbolKind {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.hash(h);
    }
}

impl Fingerprint for LangFamily {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.hash(h);
    }
}

impl<T: Fingerprint> Fingerprint for Option<T> {
    fn fingerprint(&self, h: &mut DetHasher) {
        match self {
            None => 0u8.hash(h),
            Some(v) => {
                1u8.hash(h);
                v.fingerprint(h);
            }
        }
    }
}

impl<A: Fingerprint, B: Fingerprint> Fingerprint for (A, B) {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.0.fingerprint(h);
        self.1.fingerprint(h);
    }
}

impl<A: Fingerprint, B: Fingerprint, C: Fingerprint> Fingerprint for (A, B, C) {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.0.fingerprint(h);
        self.1.fingerprint(h);
        self.2.fingerprint(h);
    }
}

impl<A: Fingerprint, B: Fingerprint, C: Fingerprint, D: Fingerprint> Fingerprint for (A, B, C, D) {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.0.fingerprint(h);
        self.1.fingerprint(h);
        self.2.fingerprint(h);
        self.3.fingerprint(h);
    }
}

impl<T: Fingerprint> Fingerprint for [T] {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.len().hash(h);
        for item in self {
            item.fingerprint(h);
        }
    }
}

impl<T: Fingerprint> Fingerprint for Vec<T> {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.as_slice().fingerprint(h);
    }
}

impl<T: Fingerprint> Fingerprint for BTreeSet<T> {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.len().hash(h);
        for item in self {
            item.fingerprint(h);
        }
    }
}

impl<K: Fingerprint, V: Fingerprint> Fingerprint for BTreeMap<K, V> {
    fn fingerprint(&self, h: &mut DetHasher) {
        self.len().hash(h);
        for (k, v) in self {
            k.fingerprint(h);
            v.fingerprint(h);
        }
    }
}

/// Key metadata used by lazy sharded [`TrackedMap`] / [`TrackedSet`] lookups
/// without allocating owned keys on borrowed queries (e.g. `K = String`, `Q = str`).
pub(super) trait LazyKey: Ord + Hash {
    /// Extract the owning `file_path` for direct file-keyed or `(file_path, ...)` tables.
    fn file_path_key(&self) -> Option<&str> {
        None
    }

    /// Extract the owning `file_path` from a `"{file_path}:..."` key.
    fn colon_prefix_file(&self) -> Option<&str> {
        None
    }

    /// Extract the owning `file_path` from a `"{file_path}::..."` key.
    fn double_colon_prefix_file(&self) -> Option<&str> {
        None
    }

    /// Shard index for `(LangFamily, type_name, member)` tables, hashing only
    /// `(family, type_name)` so all members of one type land in the same shard.
    fn type_group_shard(&self, _num_shards: u16) -> u16 {
        0
    }
}

impl LazyKey for str {
    #[inline]
    fn file_path_key(&self) -> Option<&str> {
        Some(self)
    }

    #[inline]
    fn colon_prefix_file(&self) -> Option<&str> {
        self.split_once(':').map(|(f, _)| f)
    }

    #[inline]
    fn double_colon_prefix_file(&self) -> Option<&str> {
        self.split_once("::").map(|(f, _)| f)
    }
}

impl LazyKey for String {
    #[inline]
    fn file_path_key(&self) -> Option<&str> {
        Some(self.as_str())
    }

    #[inline]
    fn colon_prefix_file(&self) -> Option<&str> {
        self.split_once(':').map(|(f, _)| f)
    }

    #[inline]
    fn double_colon_prefix_file(&self) -> Option<&str> {
        self.split_once("::").map(|(f, _)| f)
    }
}

impl<A: Ord + Hash> LazyKey for (String, A) {
    #[inline]
    fn file_path_key(&self) -> Option<&str> {
        Some(self.0.as_str())
    }
}

impl<A: Ord + Hash, B: Ord + Hash> LazyKey for (String, A, B) {
    #[inline]
    fn file_path_key(&self) -> Option<&str> {
        Some(self.0.as_str())
    }
}

impl LazyKey for (LangFamily, String) {}

impl LazyKey for (LangFamily, String, String) {
    #[inline]
    fn type_group_shard(&self, num_shards: u16) -> u16 {
        type_group_shard_id(self.0, &self.1, num_shards)
    }
}

impl LazyKey for super::structural::StructuralKey {}
impl LazyKey for (u32, Vec<String>) {}

/// Deterministic shard ID for `(family, type_name)` in `type_methods` / `type_fields`.
#[inline]
pub(super) fn type_group_shard_id(family: LangFamily, type_name: &str, num_shards: u16) -> u16 {
    let mut h = DetHasher::new();
    0x03u8.hash(&mut h);
    family.hash(&mut h);
    type_name.hash(&mut h);
    (h.finish() % u64::from(num_shards.max(1))) as u16
}

/// Incremental per-table summary enabling O(1) `len()`, `is_empty()`, and
/// whole-table fingerprint updates without scanning unhydrated shards.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TableMeta {
    pub(super) len: usize,
    pub(super) acc: u64,
}

#[inline]
pub(super) fn entry_key_hash<K: Hash + ?Sized>(table: TableId, key: &K) -> u64 {
    let mut h = DetHasher::new();
    0x02u8.hash(&mut h);
    (table as u16).hash(&mut h);
    key.hash(&mut h);
    h.finish()
}

#[inline]
pub(super) const fn entry_acc_term(key_hash: u64, value_fp: u64) -> u64 {
    splitmix64(key_hash ^ splitmix64(value_fp))
}

#[inline]
pub(super) const fn whole_fingerprint_from_meta(meta: TableMeta) -> u64 {
    non_zero(splitmix64(meta.acc ^ splitmix64(meta.len as u64)))
}

#[derive(Clone, Copy, Debug)]
pub(super) enum FileKeyMode {
    DirectOrTuple,
    ColonPrefix,
    DoubleColonPrefix,
}

impl FileKeyMode {
    #[inline]
    pub(super) fn extract_file<Q: LazyKey + ?Sized>(self, key: &Q) -> Option<&str> {
        match self {
            Self::DirectOrTuple => key.file_path_key(),
            Self::ColonPrefix => key.colon_prefix_file(),
            Self::DoubleColonPrefix => key.double_colon_prefix_file(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum SharedShardMode {
    ByBucket(u16),
    ByTypeGroup(u16),
}

impl SharedShardMode {
    #[inline]
    pub(super) fn shard_id<Q: LazyKey + ?Sized>(self, table: TableId, key: &Q) -> u16 {
        self.shard_id_of_bucket(bucket_id(table, key), key)
    }

    /// [`Self::shard_id`] for a key whose `bucket_id` the caller already has:
    /// a tracked read hashes its key once for the dependency record, and the
    /// shard is a function of the same hash.
    #[inline]
    pub(super) fn shard_id_of_bucket<Q: LazyKey + ?Sized>(self, bucket: u64, key: &Q) -> u16 {
        match self {
            Self::ByBucket(n) => (bucket % u64::from(n.max(1))) as u16,
            Self::ByTypeGroup(n) => key.type_group_shard(n),
        }
    }
}

pub(super) enum LazyMapBacking<K: Ord, V> {
    File {
        cache: Arc<super::lazy_store::FileShardCache>,
        mode: FileKeyMode,
        select: fn(&super::lazy_store::FileResolverShard) -> &BTreeMap<K, V>,
        /// Fast path for `file_symbols.contains_key` using `known_files`.
        known_files_membership: bool,
    },
    Shared {
        cache: Arc<super::lazy_store::SharedShardCache<K, V>>,
        mode: SharedShardMode,
    },
}

impl<K: Ord, V> LazyMapBacking<K, V> {
    fn errors(&self) -> &super::lazy_store::LazyErrorLatch {
        match self {
            Self::File { cache, .. } => cache.errors(),
            Self::Shared { cache, .. } => cache.errors(),
        }
    }
}

impl<K: Ord, V> fmt::Debug for LazyMapBacking<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File { .. } => f.write_str("LazyMapBacking::File"),
            Self::Shared { .. } => f.write_str("LazyMapBacking::Shared"),
        }
    }
}

impl<K: Ord, V> Clone for LazyMapBacking<K, V> {
    fn clone(&self) -> Self {
        match self {
            Self::File {
                cache,
                mode,
                select,
                known_files_membership,
            } => Self::File {
                cache: Arc::clone(cache),
                mode: *mode,
                select: *select,
                known_files_membership: *known_files_membership,
            },
            Self::Shared { cache, mode } => Self::Shared {
                cache: Arc::clone(cache),
                mode: *mode,
            },
        }
    }
}

pub(super) enum LazySetBacking<K: Ord> {
    File {
        cache: Arc<super::lazy_store::FileShardCache>,
        mode: FileKeyMode,
        select: fn(&super::lazy_store::FileResolverShard) -> &BTreeSet<K>,
    },
}

impl<K: Ord> LazySetBacking<K> {
    fn errors(&self) -> &super::lazy_store::LazyErrorLatch {
        match self {
            Self::File { cache, .. } => cache.errors(),
        }
    }
}

impl<K: Ord> fmt::Debug for LazySetBacking<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File { .. } => f.write_str("LazySetBacking::File"),
        }
    }
}

impl<K: Ord> Clone for LazySetBacking<K> {
    fn clone(&self) -> Self {
        match self {
            Self::File {
                cache,
                mode,
                select,
            } => Self::File {
                cache: Arc::clone(cache),
                mode: *mode,
                select: *select,
            },
        }
    }
}

/// A `BTreeMap` whose reads are recorded into the active thread-local
/// [`DepRecordGuard`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(
    serialize = "K: Serialize, V: Serialize",
    deserialize = "K: Ord + Deserialize<'de>, V: Deserialize<'de>"
))]
pub(super) struct TrackedMap<K: Ord, V> {
    table: TableId,
    inner: BTreeMap<K, V>,
    #[serde(skip)]
    lazy: Option<LazyMapBacking<K, V>>,
    #[serde(skip)]
    lazy_len: usize,
}

impl<K: Ord, V> TrackedMap<K, V> {
    pub(super) fn new(table: TableId) -> Self {
        Self {
            table,
            inner: BTreeMap::new(),
            lazy: None,
            lazy_len: 0,
        }
    }

    pub(super) fn table_id(&self) -> TableId {
        self.table
    }

    pub(super) fn attach_lazy(&mut self, backing: LazyMapBacking<K, V>, total_len: usize) {
        self.lazy = Some(backing);
        self.lazy_len = total_len;
    }

    pub(super) fn set_lazy_len(&mut self, total_len: usize) {
        self.lazy_len = total_len;
    }

    pub(super) fn clear(&mut self) {
        self.inner.clear();
        self.lazy = None;
        self.lazy_len = 0;
    }

    pub(super) fn replace(&mut self, map: BTreeMap<K, V>) {
        self.inner = map;
        self.lazy = None;
        self.lazy_len = 0;
    }

    pub(super) fn as_untracked(&self) -> &BTreeMap<K, V> {
        &self.inner
    }

    pub(super) fn as_mut_untracked(&mut self) -> &mut BTreeMap<K, V> {
        &mut self.inner
    }

    pub(super) fn len(&self) -> usize {
        record_bucket(whole_bucket_id(self.table));
        if self.lazy.is_some() {
            self.lazy_len
        } else {
            self.inner.len()
        }
    }

    pub(super) fn values_mut(&mut self) -> std::collections::btree_map::ValuesMut<'_, K, V> {
        self.inner.values_mut()
    }

    pub(super) fn iter(&self) -> std::collections::btree_map::Iter<'_, K, V> {
        record_bucket(whole_bucket_id(self.table));
        self.refuse_walk_when_lazy("iter");
        self.inner.iter()
    }

    pub(super) fn keys(&self) -> std::collections::btree_map::Keys<'_, K, V> {
        record_bucket(whole_bucket_id(self.table));
        self.refuse_walk_when_lazy("keys");
        self.inner.keys()
    }

    /// Record a read that depends on the whole table without walking it, for
    /// an answer taken from another table that mirrors this one's key set.
    pub(super) fn record_whole_table_read(&self) {
        record_bucket(whole_bucket_id(self.table));
    }

    /// A walk of a lazily loaded table sees only the shards a delta hydrated,
    /// so its answer can differ from a full build's. Latch that as an error:
    /// the caller discards what this resolver produced for a full build.
    fn refuse_walk_when_lazy(&self, walk: &str) {
        if let Some(backing) = self.lazy.as_ref() {
            let table = self.table;
            backing.errors().record(|| {
                format!("{walk} over the whole of lazily loaded table {table:?}")
            });
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        record_bucket(whole_bucket_id(self.table));
        if self.lazy.is_some() {
            self.lazy_len == 0
        } else {
            self.inner.is_empty()
        }
    }
}

impl<K: Ord, V> TrackedMap<K, V> {
    pub(super) fn insert(&mut self, key: K, value: V) -> Option<V> {
        self.inner.insert(key, value)
    }

    pub(super) fn entry(&mut self, key: K) -> std::collections::btree_map::Entry<'_, K, V> {
        self.inner.entry(key)
    }

    pub(super) fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.inner.remove(key)
    }

    pub(super) fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: LazyKey + ?Sized,
    {
        let bucket = bucket_id(self.table, key);
        record_bucket(bucket);
        let Some(backing) = self.lazy.as_ref() else {
            return self.inner.get(key);
        };
        match backing {
            LazyMapBacking::File {
                cache,
                mode,
                select,
                ..
            } => {
                let file = mode.extract_file(key)?;
                let slot = cache.locate(file)?;
                if slot.hydrated {
                    return self.inner.get(key);
                }
                let shard = cache.shard_at(slot, file)?;
                select(shard).get(key)
            }
            LazyMapBacking::Shared { cache, mode } => {
                let shard_id = mode.shard_id_of_bucket(bucket, key);
                if cache.is_hydrated(shard_id) {
                    return self.inner.get(key);
                }
                let shard = cache.get_or_load(shard_id)?;
                shard.get(key)
            }
        }
    }

    pub(super) fn get_key_value<Q>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: Borrow<Q>,
        Q: LazyKey + ?Sized,
    {
        let bucket = bucket_id(self.table, key);
        record_bucket(bucket);
        let Some(backing) = self.lazy.as_ref() else {
            return self.inner.get_key_value(key);
        };
        match backing {
            LazyMapBacking::File {
                cache,
                mode,
                select,
                ..
            } => {
                let file = mode.extract_file(key)?;
                let slot = cache.locate(file)?;
                if slot.hydrated {
                    return self.inner.get_key_value(key);
                }
                let shard = cache.shard_at(slot, file)?;
                select(shard).get_key_value(key)
            }
            LazyMapBacking::Shared { cache, mode } => {
                let shard_id = mode.shard_id_of_bucket(bucket, key);
                if cache.is_hydrated(shard_id) {
                    return self.inner.get_key_value(key);
                }
                let shard = cache.get_or_load(shard_id)?;
                shard.get_key_value(key)
            }
        }
    }

    pub(super) fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: LazyKey + ?Sized,
    {
        let bucket = bucket_id(self.table, key);
        record_bucket(bucket);
        let Some(backing) = self.lazy.as_ref() else {
            return self.inner.contains_key(key);
        };
        match backing {
            LazyMapBacking::File {
                cache,
                mode,
                select,
                known_files_membership,
            } => {
                let Some(file) = mode.extract_file(key) else {
                    return false;
                };
                let Some(slot) = cache.locate(file) else {
                    return false;
                };
                if slot.hydrated {
                    return self.inner.contains_key(key);
                }
                if *known_files_membership {
                    return true;
                }
                cache
                    .shard_at(slot, file)
                    .is_some_and(|shard| select(shard).contains_key(key))
            }
            LazyMapBacking::Shared { cache, mode } => {
                let shard_id = mode.shard_id_of_bucket(bucket, key);
                if cache.is_hydrated(shard_id) {
                    return self.inner.contains_key(key);
                }
                cache
                    .get_or_load(shard_id)
                    .is_some_and(|shard| shard.contains_key(key))
            }
        }
    }

    pub(super) fn range<T, R>(&self, range: R) -> std::collections::btree_map::Range<'_, K, V>
    where
        T: Ord + ?Sized,
        K: Borrow<T>,
        R: RangeBounds<T>,
    {
        record_bucket(whole_bucket_id(self.table));
        self.refuse_walk_when_lazy("range");
        self.inner.range(range)
    }

    /// Lazy-safe prefix predicate for `{file}:...`-keyed tables (e.g.
    /// `declared_types`, `scoped_receiver_types`, `field_initializers`).
    /// Records the exact same `whole_bucket_id` as `.range(prefix..)`.
    pub(super) fn any_key_with_colon_prefix<F>(&self, file: &str, prefix: &str, pred: F) -> bool
    where
        K: Borrow<str>,
        F: Fn(&str) -> bool,
    {
        record_bucket(whole_bucket_id(self.table));
        if let Some(LazyMapBacking::File { cache, select, .. }) = self.lazy.as_ref() {
            if !cache.is_hydrated(file) {
                let Some(shard) = cache.get_or_load(file) else {
                    return false;
                };
                return select(shard)
                    .range::<str, _>((
                        std::ops::Bound::Included(prefix),
                        std::ops::Bound::Unbounded,
                    ))
                    .take_while(|(k, _)| <K as Borrow<str>>::borrow(k).starts_with(prefix))
                    .any(|(k, _)| pred(<K as Borrow<str>>::borrow(k)));
            }
        }
        self.inner
            .range::<str, _>((
                std::ops::Bound::Included(prefix),
                std::ops::Bound::Unbounded,
            ))
            .take_while(|(k, _)| <K as Borrow<str>>::borrow(k).starts_with(prefix))
            .any(|(k, _)| pred(<K as Borrow<str>>::borrow(k)))
    }
}

impl<V> TrackedMap<(LangFamily, String, String), V> {
    /// Lazy-safe check for whether any method exists for `(family, type_name)`.
    /// Records the exact same `whole_bucket_id` as `.range(...)`, while touching
    /// only the single shard holding `(family, type_name)`.
    pub(super) fn any_in_type_group(&self, family: LangFamily, type_name: &str) -> bool {
        record_bucket(whole_bucket_id(self.table));
        let lower = (family, type_name.to_string(), String::new());
        if let Some(LazyMapBacking::Shared { cache, mode }) = self.lazy.as_ref() {
            let shard_id = mode.shard_id(self.table, &lower);
            if !cache.is_hydrated(shard_id) {
                let Some(shard) = cache.get_or_load(shard_id) else {
                    return false;
                };
                return shard
                    .range(lower..)
                    .next()
                    .is_some_and(|((f, t, _), _)| *f == family && t == type_name);
            }
        }
        self.inner
            .range(lower..)
            .next()
            .is_some_and(|((f, t, _), _)| *f == family && t == type_name)
    }
}

impl<K: Ord + Hash, V: Fingerprint> TrackedMap<K, V> {
    pub(super) fn write_fingerprints(&self, out: &mut BucketMap) -> TableMeta {
        let mut acc = 0u64;
        for (k, v) in &self.inner {
            let bid = bucket_id(self.table, k);
            let vfp = fingerprint_of(v);
            put_fingerprint(out, bid, vfp);
            acc = acc.wrapping_add(entry_acc_term(entry_key_hash(self.table, k), vfp));
        }
        let meta = TableMeta {
            len: self.inner.len(),
            acc,
        };
        put_fingerprint(
            out,
            whole_bucket_id(self.table),
            whole_fingerprint_from_meta(meta),
        );
        meta
    }

    /// Recompute the bucket fingerprint for a single key (or remove it if absent),
    /// update `meta` in O(1), and record the mutated bucket ID if the fingerprint changed.
    pub(super) fn refresh_key_fingerprint<Q>(
        &self,
        key: &Q,
        meta: &mut TableMeta,
        fps: &mut BucketMap,
        mutated: &mut BucketSet,
    ) where
        K: Borrow<Q>,
        Q: Ord + Hash + ?Sized,
    {
        let bid = bucket_id(self.table, key);
        let old = fps.get(&bid).copied().unwrap_or(ABSENT_FINGERPRINT);
        let new = match self.inner.get(key) {
            Some(v) => fingerprint_of(v),
            None => ABSENT_FINGERPRINT,
        };
        if old != new {
            let kh = entry_key_hash(self.table, key);
            if old != ABSENT_FINGERPRINT {
                meta.acc = meta.acc.wrapping_sub(entry_acc_term(kh, old));
                meta.len = meta.len.saturating_sub(1);
            }
            if new == ABSENT_FINGERPRINT {
                fps.remove(&bid);
            } else {
                meta.acc = meta.acc.wrapping_add(entry_acc_term(kh, new));
                meta.len += 1;
                fps.insert(bid, new);
            }
            mutated.insert(bid);
        }
    }

    /// Recompute only the whole-table bucket fingerprint in O(1) from
    /// [`TableMeta`], without scanning unhydrated shards.
    pub(super) fn refresh_whole_fingerprint_from_meta(
        &self,
        meta: TableMeta,
        fps: &mut BucketMap,
        mutated: &mut BucketSet,
    ) {
        let whole_bid = whole_bucket_id(self.table);
        let new = whole_fingerprint_from_meta(meta);
        let old = fps.get(&whole_bid).copied().unwrap_or(ABSENT_FINGERPRINT);
        if old != new {
            fps.insert(whole_bid, new);
            mutated.insert(whole_bid);
        }
    }
}

impl<K: Ord, V> Extend<(K, V)> for TrackedMap<K, V> {
    fn extend<T: IntoIterator<Item = (K, V)>>(&mut self, iter: T) {
        self.inner.extend(iter);
    }
}

/// A `BTreeSet` whose reads are recorded into the active thread-local
/// [`DepRecordGuard`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(serialize = "K: Serialize", deserialize = "K: Ord + Deserialize<'de>"))]
pub(super) struct TrackedSet<K: Ord> {
    table: TableId,
    inner: BTreeSet<K>,
    #[serde(skip)]
    lazy: Option<LazySetBacking<K>>,
    #[serde(skip)]
    lazy_len: usize,
}

impl<K: Ord> TrackedSet<K> {
    pub(super) fn new(table: TableId) -> Self {
        Self {
            table,
            inner: BTreeSet::new(),
            lazy: None,
            lazy_len: 0,
        }
    }

    pub(super) fn table_id(&self) -> TableId {
        self.table
    }

    pub(super) fn attach_lazy(&mut self, backing: LazySetBacking<K>, total_len: usize) {
        self.lazy = Some(backing);
        self.lazy_len = total_len;
    }

    pub(super) fn set_lazy_len(&mut self, total_len: usize) {
        self.lazy_len = total_len;
    }

    pub(super) fn clear(&mut self) {
        self.inner.clear();
        self.lazy = None;
        self.lazy_len = 0;
    }

    pub(super) fn replace(&mut self, set: BTreeSet<K>) {
        self.inner = set;
        self.lazy = None;
        self.lazy_len = 0;
    }

    pub(super) fn as_untracked(&self) -> &BTreeSet<K> {
        &self.inner
    }

    pub(super) fn remove<Q>(&mut self, value: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.inner.remove(value)
    }

    pub(super) fn is_empty(&self) -> bool {
        record_bucket(whole_bucket_id(self.table));
        if self.lazy.is_some() {
            self.lazy_len == 0
        } else {
            self.inner.is_empty()
        }
    }
}

impl<K: Ord> TrackedSet<K> {
    pub(super) fn insert(&mut self, value: K) -> bool {
        self.inner.insert(value)
    }

    pub(super) fn contains<Q>(&self, value: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: LazyKey + ?Sized,
    {
        record_bucket(bucket_id(self.table, value));
        let Some(backing) = self.lazy.as_ref() else {
            return self.inner.contains(value);
        };
        match backing {
            LazySetBacking::File {
                cache,
                mode,
                select,
            } => {
                let Some(file) = mode.extract_file(value) else {
                    return false;
                };
                let Some(slot) = cache.locate(file) else {
                    return false;
                };
                if slot.hydrated {
                    return self.inner.contains(value);
                }
                cache
                    .shard_at(slot, file)
                    .is_some_and(|shard| select(shard).contains(value))
            }
        }
    }

    pub(super) fn range<T, R>(&self, range: R) -> std::collections::btree_set::Range<'_, K>
    where
        T: Ord + ?Sized,
        K: Borrow<T>,
        R: RangeBounds<T>,
    {
        record_bucket(whole_bucket_id(self.table));
        if let Some(backing) = self.lazy.as_ref() {
            let table = self.table;
            backing.errors().record(|| {
                format!("range over the whole of lazily loaded table {table:?}")
            });
        }
        self.inner.range(range)
    }
}

impl TrackedSet<(String, String, String)> {
    /// Lazy-safe check for whether any entry exists in `(file, scope, _)`.
    /// Records the exact same `whole_bucket_id` as `.range(...)`.
    pub(super) fn any_in_file_scope(&self, file: &str, scope: &str) -> bool {
        record_bucket(whole_bucket_id(self.table));
        let lower = (file.to_string(), scope.to_string(), String::new());
        if let Some(LazySetBacking::File { cache, select, .. }) = self.lazy.as_ref() {
            if !cache.is_hydrated(file) {
                let Some(shard) = cache.get_or_load(file) else {
                    return false;
                };
                return select(shard)
                    .range(lower..)
                    .next()
                    .is_some_and(|(p, s, _)| p == file && s == scope);
            }
        }
        self.inner
            .range(lower..)
            .next()
            .is_some_and(|(p, s, _)| p == file && s == scope)
    }
}

impl<K: Ord + Hash> TrackedSet<K> {
    pub(super) fn write_fingerprints(&self, out: &mut BucketMap) -> TableMeta {
        let mut acc = 0u64;
        for k in &self.inner {
            let bid = bucket_id(self.table, k);
            put_fingerprint(out, bid, PRESENT_FINGERPRINT);
            acc = acc.wrapping_add(entry_acc_term(
                entry_key_hash(self.table, k),
                PRESENT_FINGERPRINT,
            ));
        }
        let meta = TableMeta {
            len: self.inner.len(),
            acc,
        };
        put_fingerprint(
            out,
            whole_bucket_id(self.table),
            whole_fingerprint_from_meta(meta),
        );
        meta
    }

    pub(super) fn refresh_key_fingerprint<Q>(
        &self,
        key: &Q,
        meta: &mut TableMeta,
        fps: &mut BucketMap,
        mutated: &mut BucketSet,
    ) where
        K: Borrow<Q>,
        Q: Ord + Hash + ?Sized,
    {
        let bid = bucket_id(self.table, key);
        let old = fps.get(&bid).copied().unwrap_or(ABSENT_FINGERPRINT);
        let new = if self.inner.contains(key) {
            PRESENT_FINGERPRINT
        } else {
            ABSENT_FINGERPRINT
        };
        if old != new {
            let kh = entry_key_hash(self.table, key);
            if old != ABSENT_FINGERPRINT {
                meta.acc = meta.acc.wrapping_sub(entry_acc_term(kh, old));
                meta.len = meta.len.saturating_sub(1);
            }
            if new == ABSENT_FINGERPRINT {
                fps.remove(&bid);
            } else {
                meta.acc = meta.acc.wrapping_add(entry_acc_term(kh, new));
                meta.len += 1;
                fps.insert(bid, new);
            }
            mutated.insert(bid);
        }
    }

    pub(super) fn refresh_whole_fingerprint_from_meta(
        &self,
        meta: TableMeta,
        fps: &mut BucketMap,
        mutated: &mut BucketSet,
    ) {
        let whole_bid = whole_bucket_id(self.table);
        let new = whole_fingerprint_from_meta(meta);
        let old = fps.get(&whole_bid).copied().unwrap_or(ABSENT_FINGERPRINT);
        if old != new {
            fps.insert(whole_bid, new);
            mutated.insert(whole_bid);
        }
    }
}

impl<K: Ord> Extend<K> for TrackedSet<K> {
    fn extend<T: IntoIterator<Item = K>>(&mut self, iter: T) {
        self.inner.extend(iter);
    }
}

/// A `Vec` whose reads record its whole-table bucket (for small manifest and
/// configuration tables).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct TrackedVec<T> {
    table: TableId,
    inner: Vec<T>,
}

impl<T> TrackedVec<T> {
    pub(super) fn new(table: TableId) -> Self {
        Self {
            table,
            inner: Vec::new(),
        }
    }

    pub(super) fn clear(&mut self) {
        self.inner.clear();
    }

    pub(super) fn replace(&mut self, values: Vec<T>) {
        self.inner = values;
    }

    pub(super) fn iter(&self) -> std::slice::Iter<'_, T> {
        record_bucket(whole_bucket_id(self.table));
        self.inner.iter()
    }

    pub(super) fn as_slice(&self) -> &[T] {
        record_bucket(whole_bucket_id(self.table));
        &self.inner
    }
}

impl<T> std::ops::Deref for TrackedVec<T> {
    type Target = [T];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl<'a, T> IntoIterator for &'a TrackedVec<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<T: fmt::Debug> TrackedVec<T> {
    pub(super) fn write_debug_fingerprint(&self, out: &mut BucketMap) {
        let mut h = DetHasher::new();
        self.inner.len().hash(&mut h);
        for item in &self.inner {
            fingerprint_debug(item, &mut h);
        }
        put_fingerprint(out, whole_bucket_id(self.table), h.finish_non_zero());
    }
}

/// A scalar/optional index value whose reads record its whole-table bucket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct TrackedValue<T> {
    table: TableId,
    inner: T,
}

impl<T> TrackedValue<T> {
    pub(super) fn new(table: TableId, inner: T) -> Self {
        Self { table, inner }
    }

    pub(super) fn set(&mut self, value: T) {
        self.inner = value;
    }

    pub(super) fn get(&self) -> &T {
        record_bucket(whole_bucket_id(self.table));
        &self.inner
    }
}

impl<T: fmt::Debug> TrackedValue<T> {
    pub(super) fn write_debug_fingerprint(&self, out: &mut BucketMap) {
        let mut h = DetHasher::new();
        fingerprint_debug(&self.inner, &mut h);
        put_fingerprint(out, whole_bucket_id(self.table), h.finish_non_zero());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_map_records_hits_and_misses_and_detects_changes() {
        let mut map = TrackedMap::new(TableId::SymbolIndex);
        map.insert("alpha".to_string(), vec!["a.rs".to_string()]);
        let mut fps_v1 = BucketMap::default();
        map.write_fingerprints(&mut fps_v1);

        let guard = DepRecordGuard::push();
        assert!(map.get("alpha").is_some());
        assert!(map.get("beta").is_none());
        let recorded = guard.finish_sorted();
        let deps: Vec<(u64, u64)> = recorded
            .iter()
            .map(|&bid| (bid, fps_v1.get(&bid).copied().unwrap_or(ABSENT_FINGERPRINT)))
            .collect();

        // Adding an unrelated key does not invalidate.
        map.insert("gamma".to_string(), vec!["g.rs".to_string()]);
        let mut fps_v2 = BucketMap::default();
        map.write_fingerprints(&mut fps_v2);
        assert!(deps.iter().all(|&(bid, fp)| fps_v2
            .get(&bid)
            .copied()
            .unwrap_or(ABSENT_FINGERPRINT)
            == fp));

        // Adding the previously-absent key "beta" DOES invalidate.
        map.insert("beta".to_string(), vec!["b.rs".to_string()]);
        let mut fps_v3 = BucketMap::default();
        map.write_fingerprints(&mut fps_v3);
        assert!(!deps.iter().all(|&(bid, fp)| fps_v3
            .get(&bid)
            .copied()
            .unwrap_or(ABSENT_FINGERPRINT)
            == fp));
    }

    #[test]
    fn nested_guard_captures_and_replays_cleanly() {
        let mut map = TrackedMap::new(TableId::ReexportChains);
        map.insert("a.ts::foo".to_string(), "b.ts".to_string());

        let outer = DepRecordGuard::push();
        let _ = map.get("x.ts::bar");
        let inner = DepRecordGuard::push();
        let _ = map.get("a.ts::foo");
        let inner_ids = inner.finish_sorted();
        record_buckets(&inner_ids);
        let outer_ids = outer.finish_sorted();

        assert_eq!(inner_ids.len(), 1);
        assert_eq!(outer_ids.len(), 2);
        assert!(outer_ids.contains(&bucket_id(TableId::ReexportChains, "a.ts::foo")));
        assert!(outer_ids.contains(&bucket_id(TableId::ReexportChains, "x.ts::bar")));
    }
}
