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

/// Set on a recorded bucket ID when the read was of a row the reading file owns
/// (see [`own_file_key_mode`]).
///
/// Such a row changes in a delta only when its file is indexed again, and a
/// file indexed again is resolved again whatever it read, so the inverted
/// index that finds the readers of a mutated bucket has no use for it. It stays
/// in the per-file list, because a full build does rebuild the row and a cached
/// resolution must notice when that gave a different one.
///
/// The flag sits on the read and not on the bucket: when the same 28-bit bucket
/// is also read for a key another file owns, both IDs are recorded.
const OWN_FILE_READ: u64 = 1 << 32;

/// The recorded reads that another file's edit can invalidate, as bucket IDs.
pub fn cross_file_buckets(index_deps: &[(u64, u64)]) -> Vec<u64> {
    index_deps
        .iter()
        .map(|&(id, _)| id)
        .filter(|id| id & OWN_FILE_READ == 0)
        .collect()
}

/// The bucket a recorded read names, without the mark of who owns the row.
#[inline]
pub(super) const fn recorded_bucket(id: u64) -> u64 {
    id & !OWN_FILE_READ
}

/// How `table` spells the owning file into its keys, for the tables whose rows
/// are written only while that file is indexed: the ones `resolver-state.sqlite`
/// keeps in per-file shards, of which a delta rewrites the changed files' alone.
///
/// `InertValues` is sharded by file too, but a post-pass over every file fills
/// it, so its reads are never taken for the reader's own.
const fn own_file_key_mode(table: TableId) -> Option<FileKeyMode> {
    match table {
        TableId::FileSymbols
        | TableId::PathModuleBindings
        | TableId::PySearchDirs
        | TableId::RustSiteScope
        | TableId::RustImplRowFiles
        | TableId::ImportBindings
        | TableId::CstyleIncludedFiles
        | TableId::ExternalImports
        | TableId::UnindexedLocalImports
        | TableId::ExternalModuleRoots
        | TableId::LocalModuleRoots
        | TableId::RustCargoExternalRoots
        | TableId::PythonImportBinds
        | TableId::PyFactsExtracted
        | TableId::JsObjects
        | TableId::GoPackageByFile
        | TableId::SwiftModuleByFile
        | TableId::JvmPackageByFile
        | TableId::RustCrateOfFile
        | TableId::RustInlineModules
        | TableId::RustSignatures
        | TableId::UnexportedSymbols
        | TableId::SharedIdentities
        | TableId::ReturnTypes
        | TableId::QualifiedNames
        | TableId::SymbolParents
        | TableId::ScopeChildren
        | TableId::ScopeLocals
        | TableId::UppercaseLocalNames
        | TableId::ValueImports
        | TableId::ModuleValueTypes
        | TableId::ModuleValueMembers
        | TableId::ModuleValueFactories
        | TableId::RustImportTargets
        | TableId::RustCfgBodies
        | TableId::RustMethodImpls
        | TableId::RustLocalBindings
        | TableId::SvelteStoreBindings
        | TableId::SvelteStoreFactories
        | TableId::PythonBases
        | TableId::PythonDecorated
        | TableId::PythonClassEnclosers
        | TableId::PythonScopedImportBindings
        | TableId::PythonAmbiguousScopedImports
        | TableId::PyLocalRebindings
        | TableId::PyMultiBoundLocals
        | TableId::PyCallableParams
        | TableId::PyAttrAssigns
        | TableId::PyTupleUnpacks
        | TableId::PyReturnShapes
        | TableId::PyFixtures
        | TableId::PyFixtureFunctions
        | TableId::PyParametrizedParams
        | TableId::KotlinFnFacts
        | TableId::KotlinBindingTypeArgs
        | TableId::CppTemplateFnFacts
        | TableId::CppBindingTypeArgs
        | TableId::SwiftUnassignedTypeMentions => Some(FileKeyMode::DirectOrTuple),
        TableId::ReceiverTypes
        | TableId::ScopedReceiverTypes
        | TableId::PoisonedReceiverKeys
        | TableId::DeclaredTypes
        | TableId::FieldInitializers => Some(FileKeyMode::ColonPrefix),
        _ => None,
    }
}

/// One recorder: the IDs read since it was pushed, and the file they are read
/// for when it is known.
#[derive(Default)]
struct RecorderFrame {
    ids: BucketSet,
    /// `None` for a frame that captures reads to be replayed for whichever
    /// file asks next: no row is that reader's own.
    owner: Option<String>,
}

thread_local! {
    static RECORDER_STACK: RefCell<Vec<RecorderFrame>> = const { RefCell::new(Vec::new()) };
}

/// RAII guard that pushes a fresh thread-local dependency bucket set onto the
/// current thread's recorder stack and pops it on drop.
pub(super) struct DepRecordGuard {
    active: bool,
}

impl DepRecordGuard {
    pub(super) fn push() -> Self {
        RECORDER_STACK.with(|stack| {
            stack.borrow_mut().push(RecorderFrame::default());
        });
        Self { active: true }
    }

    /// [`Self::push`] for the resolution of `file`, whose reads of its own rows
    /// are marked as such.
    pub(super) fn push_for_file(file: &str) -> Self {
        RECORDER_STACK.with(|stack| {
            stack.borrow_mut().push(RecorderFrame {
                ids: BucketSet::default(),
                owner: Some(file.to_string()),
            });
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
            let popped = stack.pop().unwrap_or_default().ids;
            if let Some(parent) = stack.last_mut() {
                parent.ids.extend(popped.iter().copied());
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
            top.ids.insert(id);
        }
    });
}

/// Record a read of `key` in `table`, whose bucket ID is `id`.
#[inline]
fn record_key_read<Q: LazyKey + ?Sized>(table: TableId, id: u64, key: &Q) {
    RECORDER_STACK.with(|stack| {
        if let Some(top) = stack.borrow_mut().last_mut() {
            let own = top.owner.as_deref().is_some_and(|owner| {
                own_file_key_mode(table).and_then(|mode| mode.extract_file(key)) == Some(owner)
            });
            top.ids.insert(if own { id | OWN_FILE_READ } else { id });
        }
    });
}

/// Record a scan of `file`'s own group of rows in a per-file `table`.
#[inline]
fn record_file_group_read(table: TableId, id: u64, file: &str) {
    RECORDER_STACK.with(|stack| {
        if let Some(top) = stack.borrow_mut().last_mut() {
            let own = own_file_key_mode(table).is_some() && top.owner.as_deref() == Some(file);
            top.ids.insert(if own { id | OWN_FILE_READ } else { id });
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
            top.ids.extend(ids.iter().copied());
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
/// (`268,435,456` buckets). Collisions are sound because a bucket's
/// fingerprint is the sum of its entries' terms ([`add_bucket_term`]): it
/// changes when any one of them does, and only then. Bounding the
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

/// Add `term` to the running sum held for `bucket`.
///
/// A bucket's fingerprint is the wrapping sum of what each of its entries
/// contributes, so two keys that share a 28-bit bucket ID (or a key and a scan
/// group, see [`LazyKey::scan_group`]) can each be taken out and put back on
/// their own. A delta update that knows one entry's old and new contribution
/// then arrives at the very sum a cold index computes, whatever else lives in
/// the bucket. A sum of zero is an empty bucket and is not stored.
#[inline]
pub(super) fn add_bucket_term(out: &mut BucketMap, bucket: u64, term: u64) {
    if term == 0 {
        return;
    }
    match out.entry(bucket) {
        std::collections::hash_map::Entry::Occupied(mut slot) => {
            let sum = slot.get().wrapping_add(term);
            if sum == ABSENT_FINGERPRINT {
                slot.remove();
            } else {
                *slot.get_mut() = sum;
            }
        }
        std::collections::hash_map::Entry::Vacant(slot) => {
            slot.insert(term);
        }
    }
}

/// Add `fp` to `bucket`'s fingerprint (see [`add_bucket_term`]).
#[inline]
pub(super) fn put_fingerprint(out: &mut BucketMap, bucket: u64, fp: u64) {
    add_bucket_term(out, bucket, non_zero(fp));
}

/// Domain tag separating scan-group bucket IDs from per-key ones.
const SCAN_GROUP_DOMAIN: u8 = 0x03;

/// Mixed into an entry's key hash for what it contributes to its scan group,
/// so that contribution never cancels the one it makes to its own key bucket
/// when both land in the same 28-bit bucket.
const SCAN_GROUP_SALT: u64 = 0xa076_1d64_78bd_642f;

/// Bucket ID of the scan group `parts` names in `table`.
///
/// A scan group is the set of keys one prefix scan can see: every
/// `"{file}:..."` key of one file, every member of one `(family, type)`,
/// every local of one `(file, scope)`. A reader that scans a group and looks
/// only at its keys records this bucket instead of the whole table, and the
/// bucket's fingerprint changes exactly when a key enters or leaves the group.
#[inline]
pub(super) fn scan_group_bucket_id(table: TableId, parts: impl FnOnce(&mut DetHasher)) -> u64 {
    let mut h = DetHasher::new();
    SCAN_GROUP_DOMAIN.hash(&mut h);
    (table as u16).hash(&mut h);
    parts(&mut h);
    h.finish() & KEY_BUCKET_MASK
}

/// The scan group of a `"{file}:..."` key in `table`.
#[inline]
pub(super) fn colon_file_scan_group(table: TableId, file: &str) -> u64 {
    scan_group_bucket_id(table, |h| file.hash(h))
}

/// What a present key contributes to its scan group's bucket.
#[inline]
const fn scan_group_term(key_hash: u64) -> u64 {
    entry_acc_term(key_hash ^ SCAN_GROUP_SALT, PRESENT_FINGERPRINT)
}

/// Whether `table`'s `"{file}:..."` keys are grouped by file for prefix scans.
#[inline]
const fn groups_colon_keys_by_file(table: TableId) -> bool {
    matches!(
        table,
        TableId::DeclaredTypes | TableId::ScopedReceiverTypes | TableId::FieldInitializers
    )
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

    /// Bucket ID of the scan group this key belongs to in `table`, for the
    /// tables whose prefix scans record a group instead of the whole table
    /// (see [`scan_group_bucket_id`]). The reader of such a scan must derive
    /// the same ID from what it scans for.
    fn scan_group(&self, _table: TableId) -> Option<u64> {
        None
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

    #[inline]
    fn scan_group(&self, table: TableId) -> Option<u64> {
        if !groups_colon_keys_by_file(table) {
            return None;
        }
        self.colon_prefix_file()
            .map(|file| colon_file_scan_group(table, file))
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

    #[inline]
    fn scan_group(&self, table: TableId) -> Option<u64> {
        self.as_str().scan_group(table)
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

    #[inline]
    fn scan_group(&self, table: TableId) -> Option<u64> {
        (table == TableId::ScopeLocals).then(|| {
            scan_group_bucket_id(table, |h| {
                self.0.hash(h);
                self.1.hash(h);
            })
        })
    }
}

impl LazyKey for (LangFamily, String) {}

impl LazyKey for (LangFamily, String, String) {
    #[inline]
    fn type_group_shard(&self, num_shards: u16) -> u16 {
        type_group_shard_id(self.0, &self.1, num_shards)
    }

    #[inline]
    fn scan_group(&self, table: TableId) -> Option<u64> {
        (table == TableId::TypeMethods).then(|| type_scan_group(table, self.0, &self.1))
    }
}

/// The scan group of `(family, type_name)`'s members in `table`.
#[inline]
pub(super) fn type_scan_group(table: TableId, family: LangFamily, type_name: &str) -> u64 {
    scan_group_bucket_id(table, |h| {
        family.hash(h);
        type_name.hash(h);
    })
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

/// The bucket IDs a refresh of `key` in `table` may write: its own, and its
/// scan group's when it has one. A lazily loaded fingerprint shard must be in
/// memory for each before [`TrackedMap::refresh_key_fingerprint`] runs.
pub(super) fn refresh_bucket_ids<K: LazyKey + ?Sized>(
    table: TableId,
    key: &K,
) -> (u64, Option<u64>) {
    (bucket_id(table, key), key.scan_group(table))
}

/// Replace what one entry contributes to its buckets and to `meta`.
///
/// `new` is the entry's value fingerprint now and `before` holds the one it
/// had ([`ABSENT_FINGERPRINT`] on either side for an absent key). Only this
/// entry's own terms move, so a second key sharing the 28-bit bucket neither
/// makes an unchanged key look edited nor has its contribution lost.
fn refresh_entry<K: LazyKey + ?Sized>(
    table: TableId,
    key: &K,
    before: &BucketMap,
    new: u64,
    meta: &mut TableMeta,
    fps: &mut BucketMap,
    mutated: &mut BucketSet,
) {
    let key_hash = entry_key_hash(table, key);
    let old = before.get(&key_hash).copied().unwrap_or(ABSENT_FINGERPRINT);
    if old == new {
        return;
    }
    let term = |fp: u64| {
        if fp == ABSENT_FINGERPRINT {
            0
        } else {
            entry_acc_term(key_hash, fp)
        }
    };
    let moved = term(new).wrapping_sub(term(old));
    meta.acc = meta.acc.wrapping_add(moved);
    let bid = bucket_id(table, key);
    add_bucket_term(fps, bid, moved);
    mutated.insert(bid);
    let (was, is) = (old != ABSENT_FINGERPRINT, new != ABSENT_FINGERPRINT);
    if was != is {
        if is {
            meta.len += 1;
        } else {
            meta.len = meta.len.saturating_sub(1);
        }
        if let Some(group) = key.scan_group(table) {
            let group_term = scan_group_term(key_hash);
            add_bucket_term(
                fps,
                group,
                if is {
                    group_term
                } else {
                    group_term.wrapping_neg()
                },
            );
            mutated.insert(group);
        }
    }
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
            backing
                .errors()
                .record(|| format!("{walk} over the whole of lazily loaded table {table:?}"));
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
        record_key_read(self.table, bucket, key);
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
        record_key_read(self.table, bucket, key);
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
        record_key_read(self.table, bucket, key);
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
    ///
    /// `pred` sees keys only, so what it answers depends on which keys `file`
    /// has in this table and on nothing else. Where the table groups its keys
    /// by file that is one scan-group bucket; anywhere else, and for a path
    /// holding a `:` (whose keys cannot be told from another file's), it is
    /// the whole table, as `.range(prefix..)` records.
    pub(super) fn any_key_with_colon_prefix<F>(&self, file: &str, prefix: &str, pred: F) -> bool
    where
        K: Borrow<str>,
        F: Fn(&str) -> bool,
    {
        if groups_colon_keys_by_file(self.table) && !file.contains(':') {
            record_file_group_read(self.table, colon_file_scan_group(self.table, file), file);
        } else {
            record_bucket(whole_bucket_id(self.table));
        }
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
    /// Lazy-safe check for whether any method exists for `(family, type_name)`,
    /// touching only the single shard holding `(family, type_name)`.
    ///
    /// The answer depends on that type's member names alone: on `type_methods`
    /// that is the type's scan-group bucket, on any other table the whole one.
    pub(super) fn any_in_type_group(&self, family: LangFamily, type_name: &str) -> bool {
        if self.table == TableId::TypeMethods {
            record_bucket(type_scan_group(self.table, family, type_name));
        } else {
            record_bucket(whole_bucket_id(self.table));
        }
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

impl<K: LazyKey, V: Fingerprint> TrackedMap<K, V> {
    pub(super) fn write_fingerprints(&self, out: &mut BucketMap) -> TableMeta {
        let mut acc = 0u64;
        for (k, v) in &self.inner {
            let term = entry_acc_term(entry_key_hash(self.table, k), fingerprint_of(v));
            add_bucket_term(out, bucket_id(self.table, k), term);
            if let Some(group) = k.scan_group(self.table) {
                add_bucket_term(out, group, scan_group_term(entry_key_hash(self.table, k)));
            }
            acc = acc.wrapping_add(term);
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

    /// Record `key`'s value fingerprint as it stands now, unless one is
    /// already on record: the "before" that [`Self::refresh_key_fingerprint`]
    /// takes out of the key's bucket once the table has been edited. Call it
    /// for every key an edit may add, change or remove, before the edit.
    pub(super) fn note_fingerprint<Q>(&self, key: &Q, before: &mut BucketMap)
    where
        K: Borrow<Q>,
        Q: Ord + Hash + ?Sized,
    {
        before
            .entry(entry_key_hash(self.table, key))
            .or_insert_with(|| {
                self.inner
                    .get(key)
                    .map_or(ABSENT_FINGERPRINT, fingerprint_of)
            });
    }

    /// Move `key`'s bucket (and its scan group's, and `meta`) from the value
    /// fingerprint noted in `before` to the one the table holds now, and
    /// record the buckets whose fingerprint changed. A key with nothing noted
    /// was absent before the edit.
    pub(super) fn refresh_key_fingerprint(
        &self,
        key: &K,
        before: &BucketMap,
        meta: &mut TableMeta,
        fps: &mut BucketMap,
        mutated: &mut BucketSet,
    ) {
        let new = self
            .inner
            .get(key)
            .map_or(ABSENT_FINGERPRINT, fingerprint_of);
        refresh_entry(self.table, key, before, new, meta, fps, mutated);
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
        record_key_read(self.table, bucket_id(self.table, value), value);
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
            backing
                .errors()
                .record(|| format!("range over the whole of lazily loaded table {table:?}"));
        }
        self.inner.range(range)
    }
}

impl TrackedSet<(String, String, String)> {
    /// Lazy-safe check for whether any entry exists in `(file, scope, _)`.
    ///
    /// On `scope_locals` that is the scope's scan-group bucket; on any other
    /// table it is the whole one, as `.range(...)` records.
    pub(super) fn any_in_file_scope(&self, file: &str, scope: &str) -> bool {
        if self.table == TableId::ScopeLocals {
            let group = scan_group_bucket_id(self.table, |h| {
                file.hash(h);
                scope.hash(h);
            });
            record_file_group_read(self.table, group, file);
        } else {
            record_bucket(whole_bucket_id(self.table));
        }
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

impl<K: LazyKey> TrackedSet<K> {
    pub(super) fn write_fingerprints(&self, out: &mut BucketMap) -> TableMeta {
        let mut acc = 0u64;
        for k in &self.inner {
            let term = entry_acc_term(entry_key_hash(self.table, k), PRESENT_FINGERPRINT);
            add_bucket_term(out, bucket_id(self.table, k), term);
            if let Some(group) = k.scan_group(self.table) {
                add_bucket_term(out, group, scan_group_term(entry_key_hash(self.table, k)));
            }
            acc = acc.wrapping_add(term);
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

    /// The set's [`TrackedMap::note_fingerprint`].
    pub(super) fn note_fingerprint<Q>(&self, key: &Q, before: &mut BucketMap)
    where
        K: Borrow<Q>,
        Q: Ord + Hash + ?Sized,
    {
        before
            .entry(entry_key_hash(self.table, key))
            .or_insert_with(|| {
                if self.inner.contains(key) {
                    PRESENT_FINGERPRINT
                } else {
                    ABSENT_FINGERPRINT
                }
            });
    }

    /// The set's [`TrackedMap::refresh_key_fingerprint`].
    pub(super) fn refresh_key_fingerprint(
        &self,
        key: &K,
        before: &BucketMap,
        meta: &mut TableMeta,
        fps: &mut BucketMap,
        mutated: &mut BucketSet,
    ) {
        let new = if self.inner.contains(key) {
            PRESENT_FINGERPRINT
        } else {
            ABSENT_FINGERPRINT
        };
        refresh_entry(self.table, key, before, new, meta, fps, mutated);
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

    /// Two `declared_types`-shaped keys that share a 28-bit bucket.
    fn colliding_keys(table: TableId) -> (String, String) {
        let mut seen: HashMap<u64, String> = HashMap::new();
        for i in 0..2_000_000u32 {
            let key = format!("src/f{i}.rs:Owner:field{i}@type");
            if let Some(other) = seen.insert(bucket_id(table, &key), key.clone()) {
                return (other, key);
            }
        }
        panic!("no 28-bit bucket collision among two million keys");
    }

    fn cold_fingerprints(map: &TrackedMap<String, String>) -> (BucketMap, TableMeta) {
        let mut fps = BucketMap::default();
        let meta = map.write_fingerprints(&mut fps);
        (fps, meta)
    }

    /// A file re-indexed with nothing changed must mutate no bucket, even
    /// when one of its keys shares a bucket with another file's key. The
    /// refresh used to compare the key's own fingerprint against the bucket's
    /// combined one, call the key edited, and so dirty the whole table: one
    /// appended comment re-resolved every file that had scanned it.
    #[test]
    fn an_unchanged_key_in_a_shared_bucket_mutates_nothing() {
        let table = TableId::DeclaredTypes;
        let (left, right) = colliding_keys(table);
        let mut map = TrackedMap::new(table);
        map.insert(left.clone(), "Left".to_string());
        map.insert(right.clone(), "Right".to_string());
        map.insert("src/other.rs:T:x@type".to_string(), "X".to_string());
        let (mut fps, mut meta) = cold_fingerprints(&map);
        let cold = fps.clone();

        // The delta path: note, remove, put the same value back, refresh.
        let mut before = BucketMap::default();
        map.note_fingerprint(left.as_str(), &mut before);
        map.remove(left.as_str());
        map.insert(left.clone(), "Left".to_string());
        let mut mutated = BucketSet::default();
        map.refresh_key_fingerprint(&left, &before, &mut meta, &mut fps, &mut mutated);

        assert!(mutated.is_empty(), "an unchanged key mutated {mutated:?}");
        assert_eq!(fps, cold);
        assert_eq!(meta, cold_fingerprints(&map).1);
    }

    /// Editing, removing and re-adding one of two keys in a shared bucket
    /// leaves exactly the fingerprints a cold index of the result computes,
    /// and reports the bucket (and, when the key set changed, the file's scan
    /// group) as mutated each time.
    #[test]
    fn a_refreshed_key_in_a_shared_bucket_matches_a_cold_index() {
        let table = TableId::DeclaredTypes;
        let (left, right) = colliding_keys(table);
        let shared = bucket_id(table, &left);
        let left_file = left.split_once(':').expect("file-prefixed key").0;
        let group = colon_file_scan_group(table, left_file);
        let mut map = TrackedMap::new(table);
        map.insert(left.clone(), "Left".to_string());
        map.insert(right.clone(), "Right".to_string());
        let (mut fps, mut meta) = cold_fingerprints(&map);

        let mut step = |map: &mut TrackedMap<String, String>,
                        edit: &dyn Fn(&mut TrackedMap<String, String>),
                        group_moves: bool| {
            let mut before = BucketMap::default();
            map.note_fingerprint(left.as_str(), &mut before);
            edit(map);
            let mut mutated = BucketSet::default();
            map.refresh_key_fingerprint(&left, &before, &mut meta, &mut fps, &mut mutated);
            assert!(mutated.contains(&shared));
            assert_eq!(mutated.contains(&group), group_moves);
            map.refresh_whole_fingerprint_from_meta(meta, &mut fps, &mut mutated);
            let (cold_fps, cold_meta) = cold_fingerprints(map);
            assert_eq!(fps, cold_fps);
            assert_eq!(meta, cold_meta);
        };
        step(
            &mut map,
            &|map| {
                map.insert(left.clone(), "Edited".to_string());
            },
            false,
        );
        step(
            &mut map,
            &|map| {
                map.remove(left.as_str());
            },
            true,
        );
        step(
            &mut map,
            &|map| {
                map.insert(left.clone(), "Back".to_string());
            },
            true,
        );
    }

    /// A prefix scan over one file's keys depends on that file's key set and
    /// on nothing else in the table.
    #[test]
    fn a_file_prefix_scan_depends_on_that_files_keys_only() {
        let table = TableId::DeclaredTypes;
        let mut map = TrackedMap::new(table);
        map.insert("a.rs:A:x@type".to_string(), "X".to_string());
        map.insert("b.rs:B:y@type".to_string(), "Y".to_string());
        let (fps_v1, _) = cold_fingerprints(&map);

        let guard = DepRecordGuard::push();
        assert!(map.any_key_with_colon_prefix("a.rs", "a.rs:", |key| key.ends_with(":x@type")));
        let recorded = guard.finish_sorted();
        assert_eq!(recorded, vec![colon_file_scan_group(table, "a.rs")]);
        let read = |fps: &BucketMap| -> Vec<u64> {
            recorded
                .iter()
                .map(|bid| fps.get(bid).copied().unwrap_or(ABSENT_FINGERPRINT))
                .collect()
        };

        // Another file's keys, and this file's values, are not what was read.
        map.insert("b.rs:B:z@type".to_string(), "Z".to_string());
        map.insert("a.rs:A:x@type".to_string(), "Other".to_string());
        assert_eq!(read(&cold_fingerprints(&map).0), read(&fps_v1));

        // A key entering or leaving this file's group is.
        map.insert("a.rs:A:w@type".to_string(), "W".to_string());
        assert_ne!(read(&cold_fingerprints(&map).0), read(&fps_v1));
        map.remove("a.rs:A:w@type");
        assert_eq!(read(&cold_fingerprints(&map).0), read(&fps_v1));

        // A path holding `:` cannot be told from another file's keys, and an
        // ungrouped table has no group to read: both record the whole table.
        let guard = DepRecordGuard::push();
        let _ = map.any_key_with_colon_prefix("c:d.rs", "c:d.rs:", |_| true);
        assert_eq!(guard.finish_sorted(), vec![whole_bucket_id(table)]);
        let ungrouped: TrackedMap<String, String> = TrackedMap::new(TableId::ReceiverTypes);
        let guard = DepRecordGuard::push();
        let _ = ungrouped.any_key_with_colon_prefix("a.rs", "a.rs:", |_| true);
        assert_eq!(
            guard.finish_sorted(),
            vec![whole_bucket_id(TableId::ReceiverTypes)]
        );
    }

    /// A file's reads of its own rows are kept for a full build's cache and
    /// left out of what another file's edit can invalidate; a miss, a row of
    /// another file, a table no file owns and a captured read are all kept.
    #[test]
    fn only_a_files_reads_of_its_own_rows_are_left_out_of_the_cross_file_set() {
        let mut types = TrackedMap::new(TableId::DeclaredTypes);
        types.insert("a.rs:A:x@type".to_string(), "X".to_string());
        types.insert("b.rs:B:y@type".to_string(), "Y".to_string());
        let mut names: TrackedMap<String, String> = TrackedMap::new(TableId::SymbolIndex);
        names.insert("a.rs".to_string(), "a".to_string());
        let mut inert: TrackedSet<String> = TrackedSet::new(TableId::InertValues);
        inert.insert("a.rs::V".to_string());
        let types_id = |key: &str| bucket_id(TableId::DeclaredTypes, key);

        let guard = DepRecordGuard::push_for_file("a.rs");
        let _ = types.get("a.rs:A:x@type");
        let _ = types.get("a.rs:A:gone@type");
        let _ = types.any_key_with_colon_prefix("a.rs", "a.rs:", |_| true);
        let _ = types.get("b.rs:B:y@type");
        let _ = names.get("a.rs");
        let _ = inert.contains("a.rs::V");
        let captured = {
            let inner = DepRecordGuard::push();
            let _ = types.get("a.rs:A:z@type");
            inner.finish_sorted()
        };
        let recorded: Vec<(u64, u64)> = guard
            .finish_sorted()
            .into_iter()
            .map(|id| (id, 0))
            .collect();

        let mut expected = vec![
            types_id("b.rs:B:y@type"),
            bucket_id(TableId::SymbolIndex, "a.rs"),
            bucket_id(TableId::InertValues, "a.rs::V"),
            types_id("a.rs:A:z@type"),
        ];
        expected.sort_unstable();
        assert_eq!(captured, vec![types_id("a.rs:A:z@type")]);
        assert_eq!(cross_file_buckets(&recorded), expected);
        let every: BTreeSet<u64> = recorded
            .iter()
            .map(|&(id, _)| recorded_bucket(id))
            .collect();
        for own in [
            types_id("a.rs:A:x@type"),
            types_id("a.rs:A:gone@type"),
            colon_file_scan_group(TableId::DeclaredTypes, "a.rs"),
        ] {
            assert!(every.contains(&own));
        }
    }
}
