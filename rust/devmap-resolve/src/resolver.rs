use std::borrow::{Borrow, Cow};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, RwLock};

use rayon::prelude::*;

use devmap_extract::intern::{CorpusInterner, PathId, SymbolStrId};
use devmap_extract::model::*;

use crate::model::*;

pub mod bincodec;
mod delta;
mod deps;
use deps::{
    DeclaredSlot, Fingerprint, ReceiverKey, TableId, TrackedMap, TrackedSet, TrackedValue,
    TrackedVec,
};
mod glob_memo;
mod gotypes;
mod inference;
mod interned_tables;
mod jsobjects;
mod lang_tables;
pub use lang_tables::LangTableGroup;
use lang_tables::{
    CppTables, GoTables, JvmTables, PythonTables, RustTables, SvelteTables, SwiftTables,
};
mod parse_state;
mod published;
mod snapshot;
pub use snapshot::DeltaIndexOutcome;
mod structural;

/// A protocol method's own declaration, and the conformers' declarations of it:
/// `(file, symbol)` pairs.
type ProtocolDispatch = ((String, String), Vec<(String, String)>);
use devmap_extract::tsconfig::TsProject;
use devmap_extract::{GoModule, ProjectManifests};
use gotypes::{GoCall, GoFileIndex, DISPATCH_FANOUT_CAP};

mod pytypes;
use pytypes::PythonImportBind;

/// The key a wildcard import (`from m import *`, `export * from 'm'`) takes in
/// `external_imports` and `unindexed_local_imports` when its module is not
/// indexed. Not a spelling any identifier can have, so it never collides with a
/// bound name; it is read by [`Resolver::names_a_non_local_import`], which is
/// why a star import blocks bare-name binding to a namesake.
const STAR_IMPORT: &str = "*";

/// One package-level declaration, as [`Resolver::go_package_symbols`] holds it:
/// the file that declares it, its qualified name, and its kind.
type PackageDecl = (String, String, SymbolKind);

/// Candidate file, kind, language family, and stable qualified identity.
type IndexedSymbol = (PathId, SymbolKind, LangFamily, SymbolStrId);

type CandidateSet = Arc<[(String, String)]>;

/// Outcome of the X42 implicit-receiver lookup (`self.m()` / `this.m()` / …).
///
/// `VirtualOverride` is distinct from “no answer”: a unique declaration on the
/// enclosing type (or a unique inherited one) is still the wrong *deterministic*
/// target when an indexed subtype overrides the same name, because `self` can
/// be that subtype at runtime. Call-site emission must abstain into the
/// unresolved ledger rather than fall through to `SameFile`.
/// Where a Rust path's first segment can be placed.
///
/// `Keyword` is `crate` / `self` / `super`. `Crate` is one indexed crate
/// root of that name. `Child` is a module file under this module and not
/// a crate. `Ambiguous` is a name two crates claim, or a name that is both
/// a child module and a crate. `Unknown` is everything else — `std`, an
/// external crate, a path this file does not contain — and the call ladder
/// leaves it for classification.
enum RustPathRoot {
    Keyword,
    Crate(String),
    Child,
    Ambiguous,
    Unknown,
}

enum RustModulePlace {
    Unique(String),
    Ambiguous,
    Absent,
}

enum ImplicitReceiverAnswer {
    Unique {
        target_file: String,
        target_symbol: String,
        receiver_type: String,
    },
    VirtualOverride,
    /// The Python heritage walk reached a bound before it could answer; the
    /// reason names the bound.
    HeritageCap(String),
}

fn escaped_evidence_bytes(value: &str) -> u64 {
    value.bytes().fold(0u64, |total, byte| {
        // Ordinary printable ASCII is literal in both compact JSON and Rust
        // Debug strings. Keep the six-byte bound for quotes, backslashes,
        // control characters and each UTF-8 byte that may need escaping.
        total.saturating_add(
            if (0x20..=0x7e).contains(&byte) && !matches!(byte, b'"' | b'\\') {
                1
            } else {
                6
            },
        )
    })
}

/// One shared answer to "which declarations does this bare name have, seen
/// from here".
struct GlobalCandidates {
    /// The sorted, distinct targets — or, when a budget cut the set short, its
    /// retained prefix (empty when the lookup was skipped).
    rows: CandidateSet,
    /// How many *distinct targets* the name has. Two declarations that share a
    /// file and a graph identity — `#ifdef` variants of one C function, the
    /// overloads of one method — are one target: an edge names the identity, so
    /// binding to it is true of every declaration at once. Meaningless when
    /// [`Self::cap`] says the lookup was skipped.
    declarations: usize,
    /// Set when a budget degraded this set; see [`CandidateCap`].
    cap: Option<CandidateCap>,
    /// Index bucket IDs read while computing this candidate set, replayed on
    /// cache hits so every caller records the same cross-file dependencies.
    deps: Vec<u64>,
}

/// How a resolution budget degraded one candidate set. Only ever built under
/// [`LimitPolicy::Degrade`]; under `Refuse` the budget is an error instead.
struct CandidateCap {
    /// The budget that was exceeded, by [`ResolutionLimitError::resource`].
    limit: Arc<str>,
    /// `false` when the lookup was skipped outright, so `declarations` and
    /// `rows` say nothing about the name.
    looked_up: bool,
    /// Distinct targets the list held before the cut, so a capped row's dropped
    /// count is `distinct_total - rows.len()` exactly. `declarations` cannot
    /// say it: it counts declarations, and two that share a file and an
    /// identity are one target after the dedup. Zero when the lookup was
    /// skipped.
    distinct_total: usize,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum CandidateView {
    Global,
    RustCrateSet(Option<usize>),
    Path(Box<str>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum CandidateViewRef<'a> {
    Global,
    RustCrateSet(Option<usize>),
    Path(&'a str),
}

impl CandidateView {
    fn as_ref(&self) -> CandidateViewRef<'_> {
        match self {
            Self::Global => CandidateViewRef::Global,
            Self::RustCrateSet(id) => CandidateViewRef::RustCrateSet(*id),
            Self::Path(path) => CandidateViewRef::Path(path),
        }
    }
}

impl CandidateViewRef<'_> {
    fn to_owned(self) -> CandidateView {
        match self {
            Self::Global => CandidateView::Global,
            Self::RustCrateSet(id) => CandidateView::RustCrateSet(id),
            Self::Path(path) => CandidateView::Path(Box::from(path)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CandidateKey {
    family: LangFamily,
    caller_in_type: bool,
    name: Box<str>,
    view: CandidateView,
}

#[derive(Clone, Copy, Debug)]
struct CandidateKeyRef<'a> {
    family: LangFamily,
    caller_in_type: bool,
    name: &'a str,
    view: CandidateViewRef<'a>,
}

impl CandidateKeyRef<'_> {
    fn to_owned(self) -> CandidateKey {
        CandidateKey {
            family: self.family,
            caller_in_type: self.caller_in_type,
            name: Box::from(self.name),
            view: self.view.to_owned(),
        }
    }
}

trait CandidateKeyLike {
    fn family(&self) -> LangFamily;
    fn caller_in_type(&self) -> bool;
    fn name(&self) -> &str;
    fn view(&self) -> CandidateViewRef<'_>;
}

impl CandidateKeyLike for CandidateKey {
    fn family(&self) -> LangFamily {
        self.family
    }

    fn caller_in_type(&self) -> bool {
        self.caller_in_type
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn view(&self) -> CandidateViewRef<'_> {
        self.view.as_ref()
    }
}

impl CandidateKeyLike for CandidateKeyRef<'_> {
    fn family(&self) -> LangFamily {
        self.family
    }

    fn caller_in_type(&self) -> bool {
        self.caller_in_type
    }

    fn name(&self) -> &str {
        self.name
    }

    fn view(&self) -> CandidateViewRef<'_> {
        self.view
    }
}

impl<'a> Borrow<dyn CandidateKeyLike + 'a> for CandidateKey {
    fn borrow(&self) -> &(dyn CandidateKeyLike + 'a) {
        self
    }
}

impl PartialEq for dyn CandidateKeyLike + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.family() == other.family()
            && self.caller_in_type() == other.caller_in_type()
            && self.name() == other.name()
            && self.view() == other.view()
    }
}

impl Eq for dyn CandidateKeyLike + '_ {}

impl std::hash::Hash for dyn CandidateKeyLike + '_ {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.family().hash(state);
        self.caller_in_type().hash(state);
        self.name().hash(state);
        self.view().hash(state);
    }
}

impl std::hash::Hash for CandidateKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self as &dyn CandidateKeyLike).hash(state);
    }
}

#[derive(Default)]
struct GlobalCandidateCache {
    sets: HashMap<CandidateKey, Arc<GlobalCandidates>>,
    visits: u64,
    retained_bytes: u64,
    /// Escaped-JSON upper bound of every distinct ambiguous list held, charged
    /// once per list however many sites share it.
    evidence_bytes: u64,
    /// `true` on the deterministic degrade pass: a budget that would have
    /// refused the resolution degrades the set instead.
    degrade: bool,
}

fn charge(
    value: &mut u64,
    additional: u64,
    limit: u64,
    resource: &'static str,
) -> Result<(), ResolutionLimitError> {
    let attempted = value.saturating_add(additional);
    if attempted > limit {
        return Err(ResolutionLimitError {
            resource,
            limit,
            attempted,
        });
    }
    *value = attempted;
    Ok(())
}

/// The conservative JSON/Debug upper bound of one candidate list.
fn evidence_bytes_of(candidates: &[(String, String)]) -> u64 {
    candidates.iter().fold(64u64, |total, (file, symbol)| {
        total.saturating_add(16 + escaped_evidence_bytes(file) + escaped_evidence_bytes(symbol))
    })
}

/// Where the name a resolution rung failed on was written.
///
/// The tiers in [`UnresolvedClass`] are stated over evidence, and the evidence
/// available for a name differs by position: a *value* is answered by the
/// scope's bindings, the language's builtins and the file's imports, while a
/// *type* additionally has the qualifier the author wrote beside it and the
/// language's prelude. Passing the position explicitly is what lets
/// [`Resolver::classify_unresolved`] consult only the rungs whose evidence
/// actually exists, instead of a caller pre-deciding which class to file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UsePosition<'a> {
    /// A call or expression-position identifier, with its exact receiver
    /// binding and optional AST receiver metadata. Graph caller scopes cannot
    /// distinguish anonymous callbacks.
    Value {
        receiver_binding: Option<&'a LocalBinding>,
        receiver_kind: Option<devmap_extract::model::ReceiverKind>,
        receiver_dom_type: Option<devmap_extract::model::DomType>,
    },
    /// A type annotation. `types` names the value this annotation types — `t`
    /// for `t *testing.T` — when the extractor recorded one, because that is
    /// the key the `TypeQualifier` sibling was indexed under.
    Type {
        types: Option<&'a str>,
        /// The annotation's own enclosing symbol, `None` when unscoped. Not the
        /// substituted source path, which names no `declared_types` scope.
        scope: Option<&'a str>,
    },
}

impl<'a> UsePosition<'a> {
    fn value_at(extraction: &'a Extraction, start_byte: usize, receiver: Option<&str>) -> Self {
        Self::Value {
            receiver_binding: receiver.and_then(|receiver| {
                extraction
                    .local_binding_at(start_byte, Resolver::path_root(receiver))
                    .or_else(|| extraction.local_binding_at(start_byte, receiver))
            }),
            receiver_kind: None,
            receiver_dom_type: None,
        }
    }

    fn call_at(extraction: &'a Extraction, call: &'a devmap_extract::model::ExtractedCall) -> Self {
        let receiver = call.receiver_expr.as_deref();
        Self::Value {
            receiver_binding: receiver.and_then(|receiver| {
                extraction
                    .local_binding_at(call.span.start_byte, Resolver::path_root(receiver))
                    .or_else(|| extraction.local_binding_at(call.span.start_byte, receiver))
            }),
            receiver_kind: call.receiver_kind,
            receiver_dom_type: call.receiver_dom_type,
        }
    }
}

/// Member index keyed by `(LangFamily, type_name, member_name)` -> `(file, qualified_name)`.
type TypeMemberIndex =
    TrackedMap<(LangFamily, SymbolStrId, SymbolStrId), Vec<(PathId, SymbolStrId)>>;

/// Whether a file's stylesheet applies to the whole document.
///
/// True for a standalone stylesheet and for a plain page; false for every
/// template language, because Svelte, Vue and Astro each scope a component's
/// `<style>` to that component's own elements. Keyed on the language rather than
/// the extension so the one place that decides it is the same place
/// `detect_language` already answered.
///
/// `:global(.x)` in a component is deliberately **not** detected. It is the one
/// way a component legitimately declares a document-wide class, and honouring it
/// would need the extractor to mark the declaration — a field on the payload. So
/// a `:global` class answers its own file and nothing else: a missing edge, which
/// a reader can see, rather than a wrong one, which they cannot.
fn is_global_stylesheet(language: &str) -> bool {
    matches!(language, "css" | "html")
}

/// One file's declaration of a markup or stylesheet identity.
///
/// The flag is what makes cross-file resolution decidable. A component's
/// `<style>` is **scoped**: Svelte, Vue and Astro each compile it to rules that
/// match only that component's own elements, so a `.selected` declared in
/// `TaskBoard.svelte` cannot style `BranchList.svelte`'s markup, and an edge
/// saying otherwise is false however unique the name is. A standalone
/// stylesheet, and a `<style>` in a plain page, are global and can.
///
/// Measured on GitPulse before this flag existed: 672 cross-file selector edges,
/// 668 of them into the global `src/app.css` and correct, and three of the
/// remaining four into another component's scoped stylesheet and wrong.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct SelectorDeclaration {
    file: String,
    /// Whether the declaring file's stylesheet is document-wide: a `.css`,
    /// `.scss` or `.less` file, or an `.html` page.
    in_global_sheet: bool,
}

/// One Python file's `sys.path`, as far as its own source fixes it.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct PySearchPath {
    /// Module-level inserts: the byte offset of each, and its repo-relative
    /// directory. An import after the offset resolves through it.
    entries: Vec<(usize, String)>,
    /// Directories inserted inside a function or class body. Such an insert
    /// may run before any import in the file, so it only vetoes: a module it
    /// could supply is not linked through `entries` unless both name the
    /// same file.
    vetoes: Vec<String>,
    /// An insert this file makes somewhere the source does not fix — an
    /// unreadable in-function directory, or one above the repository root —
    /// could supply any module, so no `sys.path`-derived link is made.
    veto_all: bool,
}

/// `(file, scope)` → local name → the `(file, declared name)` that import binds, or none.
type ScopedImportBindings =
    TrackedMap<(String, String), BTreeMap<String, Option<(String, String)>>>;

/// `(file, parent scope, bare name)` → what that scope declares by that name.
type ScopeChildren = TrackedMap<(PathId, SymbolStrId, SymbolStrId), Vec<(SymbolKind, SymbolStrId)>>;

impl Fingerprint for SelectorDeclaration {
    fn fingerprint(&self, h: &mut deps::DetHasher) {
        self.file.fingerprint(h);
        self.in_global_sheet.fingerprint(h);
    }
}

impl Fingerprint for PySearchPath {
    fn fingerprint(&self, h: &mut deps::DetHasher) {
        self.entries.fingerprint(h);
        self.vetoes.fingerprint(h);
        self.veto_all.fingerprint(h);
    }
}

impl Fingerprint for devmap_extract::model::PyReturnFact {
    fn fingerprint(&self, h: &mut deps::DetHasher) {
        deps::fingerprint_debug(self, h);
    }
}

impl Fingerprint for devmap_extract::model::SwiftTypeAlias {
    fn fingerprint(&self, h: &mut deps::DetHasher) {
        deps::fingerprint_debug(self, h);
    }
}

impl Fingerprint for devmap_extract::model::KotlinFnFact {
    fn fingerprint(&self, h: &mut deps::DetHasher) {
        deps::fingerprint_debug(self, h);
    }
}

impl Fingerprint for devmap_extract::model::KotlinCallTypeArg {
    fn fingerprint(&self, h: &mut deps::DetHasher) {
        deps::fingerprint_debug(self, h);
    }
}

impl Fingerprint for devmap_extract::model::CppTemplateFnFact {
    fn fingerprint(&self, h: &mut deps::DetHasher) {
        deps::fingerprint_debug(self, h);
    }
}

impl Fingerprint for devmap_extract::model::CppCallTypeArg {
    fn fingerprint(&self, h: &mut deps::DetHasher) {
        deps::fingerprint_debug(self, h);
    }
}

impl Fingerprint for PythonImportBind {
    fn fingerprint(&self, h: &mut deps::DetHasher) {
        deps::fingerprint_debug(self, h);
    }
}

impl Fingerprint for jsobjects::FileObjects {
    fn fingerprint(&self, h: &mut deps::DetHasher) {
        deps::fingerprint_debug(self, h);
    }
}

impl Fingerprint for rust_site_scope::RustRestrictedHop {
    fn fingerprint(&self, h: &mut deps::DetHasher) {
        deps::fingerprint_debug(self, h);
    }
}

impl Fingerprint for rust_site_scope::RustRestrictedGlobTarget {
    fn fingerprint(&self, h: &mut deps::DetHasher) {
        deps::fingerprint_debug(self, h);
    }
}

impl Fingerprint for rust_site_scope::CrateMacros {
    fn fingerprint(&self, h: &mut deps::DetHasher) {
        deps::fingerprint_debug(self, h);
    }
}

impl Fingerprint for rust_site_scope::RustImplRecord {
    fn fingerprint(&self, h: &mut deps::DetHasher) {
        deps::fingerprint_debug(self, h);
    }
}

type RustLocalSummary = (
    Option<SymbolStrId>,
    Option<SymbolStrId>,
    Option<SymbolStrId>,
);

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Resolver {
    /// Deterministic string interner deduplicating repeated file paths (`PathId`)
    /// and symbol/scope/type names (`SymbolStrId`) across the high-cardinality
    /// index tables below.
    interner: CorpusInterner,
    /// Bytes of text the interner held after the last full index. An update
    /// only adds to it: see [`Self::interner_outgrown`].
    interner_indexed_bytes: usize,
    symbol_index: TrackedMap<SymbolStrId, Vec<IndexedSymbol>>,
    file_symbols: TrackedMap<PathId, Vec<SymbolStrId>>, // file_path -> symbol_names
    /// Markup and stylesheet declarations, by their selector-form name:
    /// `[data-add-repo]`, `.nav-heading`, `#repo-heading`, `--gap-x` -> the
    /// files that declare them, deduplicated and sorted.
    ///
    /// **A second namespace, on purpose.** These names do not live in the same
    /// space as identifiers, and `symbol_index` is keyed by qualified name for
    /// rungs that reason about imports, receivers and packages — none of which a
    /// CSS class has. Putting them in one index would let the code ladder's
    /// unique-global rung answer a class with a function: a class called `menu`
    /// is not `fn menu`, and an edge between them is a fabrication, not a
    /// coarser answer. Kept apart, the only thing that can answer a selector is
    /// a markup or stylesheet declaration.
    selector_symbols: TrackedMap<String, Vec<SelectorDeclaration>>,
    /// Entry points a runtime dispatches by name — Metal `kernel`, `vertex` and
    /// `fragment` functions, plain or stamped by a macro — by bare name, to the
    /// files that declare them, deduplicated and sorted.
    ///
    /// The only thing that can answer a [`ReferenceKind::EntryName`], and kept
    /// out of `symbol_index` for the reason `selector_symbols` is: a string
    /// naming `"reduce"` is not a reference to every `fn reduce`, and only a
    /// declaration the runtime itself looks up by name is a target a string can
    /// mean.
    entry_names: TrackedMap<String, Vec<String>>,
    /// Every indexed file, grouped by its parent directory, each group sorted.
    ///
    /// Three call sites answered "which files sit directly in this directory"
    /// by scanning *every* key of `file_symbols` and calling `parent_dir` on
    /// each: `go_files_in_dir`, the package-suffix fallback in
    /// `resolve_go_import`, and `files_in_dir_with_extensions`. Go import
    /// resolution calls the first up to four times per import, so the cost was
    /// O(imports x files in the repository) — and `parent_dir` allocates twice
    /// per call, through `Path::parent` and `to_string_lossy().replace()`.
    ///
    /// Measured on scholarlm (1,942 Go files) with `sample`: 500 of the 825
    /// samples inside `index_extractions` were this scan, 267 of them in
    /// `parent_dir` alone.
    ///
    /// Grouping once costs one `parent_dir` per file per build and turns each
    /// of those scans into a lookup. Built from `file_symbols` rather than from
    /// the extractions so it holds exactly the population the scans walked —
    /// `file_symbols` takes an entry per extraction unconditionally, including
    /// files that declare no symbol.
    files_by_dir: TrackedMap<PathId, Vec<PathId>>,
    /// The `Cargo.toml` packages the manifest pass read, so a crate is also
    /// known by the names its manifest gives it — `[package] name` and `[lib]
    /// name` — and not only by its directory. Set by
    /// [`Self::index_project_manifests`], which a caller runs before
    /// [`Self::index_extractions`]; that one builds `rust_crate_roots` from it.
    #[serde(skip, default = "snapshot::default_rust_manifest_crates")]
    rust_manifest_crates: TrackedVec<devmap_extract::RustCrateManifest>,
    /// The Python source roots each manifest declares, deepest directory
    /// first. Set by [`Self::index_project_manifests`]; read by
    /// [`Self::python_root_candidates`].
    #[serde(skip, default = "snapshot::default_python_manifest_roots")]
    python_manifest_roots: TrackedVec<devmap_extract::pyproject::PythonSourceRoots>,
    /// The Swift targets the manifests declare; see [`Self::swift_modules_of`].
    #[serde(skip, default = "snapshot::default_swift_targets")]
    swift_targets: TrackedVec<devmap_extract::SwiftTarget>,
    /// `(file, qualified name)` of every declaration the language hides from
    /// other files: a Swift `private`/`fileprivate`, a non-exported binding of
    /// a TS/JS module, a non-`pub` Rust item. Read by the bare-name rung so
    /// it never binds a name its caller cannot see (S2).
    unexported_symbols: TrackedSet<(PathId, SymbolStrId)>,
    /// Precomputed set of `symbol_index` keys that have at least one entry in
    /// `unexported_symbols`. Derived from `symbol_index` and
    /// `unexported_symbols` during indexing, delta updates, and snapshot load.
    /// `global_candidates` clones and looks up `(path, identity)` pairs only
    /// for a listed name; every name still has each hit's read recorded.
    #[serde(skip)]
    names_with_unexported: HashSet<SymbolStrId>,
    /// `<file>::<exported name>` -> the file that declares it, for
    /// `export { x } from './m'`. See `compute_reexport_chains`.
    reexport_chains: TrackedMap<(PathId, SymbolStrId), SymbolStrId>,
    /// TypeScript / JavaScript module export graph: per-file outgoing named,
    /// namespace (`export * as ns`), and wildcard (`export *`) re-export edges.
    ts_export_graph: TrackedMap<String, ts_export_graph::TsModuleExportNode>,
    /// Set when the glob expansion behind `reexport_chains` or restricted
    /// Rust glob expansion stopped at `REEXPORT_GLOB_MAX_HOPS`, so the chains
    /// are a partial map. See [`Self::reexport_glob_cutoff`].
    reexport_glob_cutoff: TrackedValue<Option<ReexportGlobCutoff>>,
    /// `<file>` -> the local binding its `export default` publishes. What an
    /// importer's `import X from` and a barrel's `export { default } from` ask
    /// for by the name `default`; see `default_binding`.
    default_exports: TrackedMap<String, String>,
    receiver_types: TrackedMap<(PathId, SymbolStrId), SymbolStrId>, // (file_path, var_name) -> ClassType
    /// (file_path, enclosing_symbol, var_name) -> ClassType.
    ///
    /// A receiver variable belongs to one method, not to a whole file. Keying
    /// only by file let `func (s *A)` and `func (s *B)` in one file collide
    /// (SC9). Both maps refuse to answer once a key is claimed by two types.
    scoped_receiver_types: TrackedMap<(PathId, SymbolStrId, SymbolStrId), SymbolStrId>,
    /// Keys claimed by more than one type, in either map. Never resolved:
    /// abstaining is correct, answering with the winner of a race is not.
    poisoned_receiver_keys: TrackedSet<ReceiverKey>,
    type_methods: TypeMemberIndex,
    type_fields: TypeMemberIndex,
    /// `(family, type name)` -> the type names it declares as supertypes.
    ///
    /// X42. Built from the `Heritage` / `HeritageInterface` references the
    /// extractor already emits — the same rows that produce `Extends` and
    /// `Implements` edges — so nothing new is parsed and no naming convention
    /// is consulted. It exists because `self.m()` where `m` is declared by a
    /// base class is a *receiver-type* fact, and until this map there was no
    /// way to state it: the ladder fell through to the global rung and bound
    /// the call by bare name, at HIGH, to whichever declaration happened to be
    /// unique.
    ///
    /// Flat by bare type name, exactly as `type_methods` is, so it adds no
    /// namespace imprecision that map does not already carry — and the walk
    /// that reads it refuses to continue through a type name two files declare,
    /// where the chain stops being identifiable.
    supertypes: TrackedMap<(LangFamily, String), BTreeSet<String>>,
    /// Which names of which file an import or a re-export anywhere in the corpus
    /// asks for, as `published::import_key`s. No rung reads it: it tells
    /// [`Self::update_extractions_delta`] whether an edit moves a name another
    /// file's index entries were built from. A file-scoped update adds to it and
    /// takes nothing out, which can cost a full index and never an answer.
    imported_names: BTreeSet<u64>,
    /// Reverse of [`Self::supertypes`]: `(family, type name)` → indexed subtypes.
    ///
    /// Built from the same heritage rows. X42's virtual-`self` guard walks this
    /// to see whether an indexed subtype overrides a method the enclosing type
    /// (or a base) uniquely declares — if so, a `ReceiverType` edge would claim
    /// a runtime target the subtype can steal.
    subtypes: TrackedMap<(LangFamily, String), BTreeSet<String>>,
    /// Ruby module inclusion edges (`include M` / `prepend M` from `heritage.rs`):
    /// `module name` → indexed classes/modules that include or prepend it.
    ruby_mixin_includers: TrackedMap<String, BTreeSet<String>>,
    /// Per-file local import name → (target file, exported symbol) for import-scoped calls (G6).
    import_bindings: TrackedMap<PathId, BTreeMap<SymbolStrId, (PathId, SymbolStrId)>>,
    /// Indexed files each C-family file directly `#include`s / `#import`s.
    /// Unlike named-import languages, `#include "s.hpp"` imports every
    /// declaration in `s.hpp` rather than binding each type name in
    /// `import_bindings`, so `type_method_target` checks this set to
    /// corroborate `Type::static_method()` calls.
    cstyle_included_files: TrackedMap<String, BTreeSet<String>>,
    /// `(importing file, local name)` → the `(file, name)` that **declares** the
    /// value a named import binds, for the subset of `import_bindings` that
    /// name a declared value rather than a module.
    ///
    /// `import { svc } from './service'` and `from pkg import obj` bind a
    /// *value*; `import * as service`, `import pkg` and a Python submodule
    /// bound by `from pkg import cmd` bind a *module*. Both land in
    /// `import_bindings` with the same shape, and the module-member rung (2b)
    /// read every one of them as a module: `svc.zzhelper()` bound to a free
    /// function `zzhelper` that merely shares the module, at DETERMINISTIC.
    /// Recorded at the one place the binding is made, because only there is it
    /// known which branch chose the target — inferring it afterwards from
    /// `file_symbols` cannot tell `service.py` declaring `service` from the
    /// module `service` itself.
    value_imports: TrackedMap<(PathId, SymbolStrId), (PathId, SymbolStrId)>,
    /// `(file, name)` → the one indexed class a **module-scope** value is an
    /// instance of: `export const svc = new SvcClass()`, Python
    /// `service = Service()`.
    ///
    /// Kept apart from `receiver_types`, whose `file:var` key is written by
    /// every assignment in the file whatever its scope — so a function-local
    /// `const svc = new Other()` would lend the exported `svc` its type. This
    /// map is written only from the declaration's own initializer, and
    /// withdrawn when anything else in the file assigns the name. It is what a
    /// value import is typed by in another file, which is the whole shape of a
    /// singleton service: declared once, called everywhere else.
    module_value_types: TrackedMap<(String, String), String>,
    /// Qualified names of the JS/TS module-scope values the extractor read as a
    /// literal — `export const LIMIT = 3`, `const SCOPE = 'project'`,
    /// `const TABLE = { a: 1 }`. Nothing a call could run: a `LIMIT()` is not a
    /// call to it. See `index_inert_values`.
    inert_values: TrackedSet<String>,
    /// The JS/TS files that state an `export * from …`. `export *` forwards every
    /// name but `default` (ES 15.2.3.5); a file in this set is where a default
    /// import that found nothing is told why.
    star_export_files: TrackedSet<String>,
    /// `(file, name)` → the names a module-scope value's **own declaration**
    /// carries: the shorthand properties of `export const api = { get, post }`
    /// and the methods written inside `export const log = { info() {…} }`.
    ///
    /// The evidence that makes `api.get()` a call to the module's `get`. A
    /// named value import is not a module, so its members are not the
    /// module's free functions in general — `svc.helper()` on a service
    /// instance is never a sibling `function helper` — but an object literal
    /// built from those functions is exactly that. Only a name the literal
    /// itself spells is admitted, so the coincidence stays refused.
    module_value_members: TrackedMap<(String, String), BTreeSet<String>>,
    /// `file` → how each of its module-scope JS/TS const objects is built, in
    /// source order. Read only through [`Self::object_member_target`].
    js_objects: TrackedMap<String, jsobjects::FileObjects>,
    /// Structural object shapes inferred for JS/TS/TSX/Svelte factory functions
    /// and structural `type` aliases via bounded fixed-point propagation.
    structural_types: TrackedMap<structural::StructuralKey, structural::StructuralShape>,
    /// Structural `type` alias name → defining file paths (sorted, deduplicated),
    /// for cross-file lookup when a file refers to a structural type alias.
    structural_aliases_by_name: TrackedMap<String, Vec<String>>,
    /// `(file, qualified name)` → the return type a callable's declaration
    /// writes, as the extractor recorded it. What types a factory-built value;
    /// read only through [`Self::factory_return_type`].
    return_types: TrackedMap<(PathId, SymbolStrId), SymbolStrId>,
    /// `(file, name)` → the initializer shape of a module-scope value built by
    /// a call that is not a class: `var r = NewRegistry()`, `export const s =
    /// createService()`. Resolved lazily, because the factory may be declared
    /// in a file indexed after this one.
    module_value_factories: TrackedMap<(String, String), (LangFamily, String)>,
    /// `file:scope:var` and `file:var` → the *declared* type name of a value,
    /// whether or not that type is indexed (SC25).
    ///
    /// Distinct from `receiver_types`, which only records a binding when the
    /// type resolves to exactly one indexed `Class`/`Struct` — it exists to
    /// dispatch a method onto a known symbol, so an unindexed type is correctly
    /// no use to it. This map answers the opposite question: *what did the
    /// author write*, so a receiver typed by an external package can be
    /// recognised even though nothing about it is indexable.
    declared_types:
        TrackedMap<(PathId, Option<SymbolStrId>, SymbolStrId, DeclaredSlot), SymbolStrId>,
    /// Per-file local import name → module specifier, for imports whose module
    /// resolved to **no indexed file** (SC18).
    ///
    /// This is the evidence that separates "comes from outside the corpus" from
    /// "we failed to resolve it". `strings.TrimSpace` and `useState` are not
    /// resolution defects — the `strings` and `react` imports prove the corpus
    /// never contained them. Populated alongside `import_bindings` from the same
    /// walk, so a specifier lands in exactly one of the two maps.
    external_imports: TrackedMap<PathId, BTreeMap<SymbolStrId, SymbolStrId>>,
    /// Per-file local import name → module specifier, for imports whose
    /// specifier is **relative** and whose target is not indexed.
    ///
    /// Deliberately not `external_imports`. `.helpers`, `./util`, `super::x`
    /// and `crate::y` are intra-repository by construction: the specifier is
    /// resolved against this file's own directory, so it cannot name anything
    /// outside the corpus. Failing to resolve one means the target was not
    /// indexed — gitignored, over the size cap, generated — which is an index
    /// gap, not evidence that the name comes from outside. Filing it under
    /// `External` launders a gap into the tier printed as not-worth-acting-on.
    ///
    /// Kept as its own map rather than dropped, so the specifier survives as
    /// evidence in the ledger's reason string.
    unindexed_local_imports: TrackedMap<PathId, BTreeMap<SymbolStrId, SymbolStrId>>,
    /// Per-file set of **module-path roots** this file's imports name, split
    /// into the two halves `external_imports` and `unindexed_local_imports`
    /// already draw: outside the corpus, and repo-relative-but-unindexed.
    ///
    /// X43. A Rust path is addressable without a `use` of its root —
    /// `use serde_json::Value;` makes `Value` a binding but leaves
    /// `serde_json::from_str(...)` written as a path, whose *root* is a key
    /// neither existing map has. These are those roots, derived from the same
    /// walk so the three maps cannot disagree about what a specifier meant.
    ///
    /// Consulted only for a receiver that is syntactically a path (it contains
    /// `::`), which is what keeps a local variable sharing a crate's name out
    /// of reach — a binding cannot contain `::`.
    external_module_roots: TrackedMap<String, BTreeSet<String>>,
    /// The repo-relative half of the above. A path rooted here is an index gap,
    /// never `External`.
    local_module_roots: TrackedMap<String, BTreeSet<String>>,
    /// (file, bare symbol name) → qualified name. Edge endpoints are graph
    /// identities, not bare words: emitting `open` instead of `app.py::open`
    /// makes an edge unjoinable to the node it names.
    qualified_names: TrackedMap<(PathId, SymbolStrId), Option<SymbolStrId>>,
    /// `(file, qualified name)` identities that more than one callable of one
    /// container declares in that file: Kotlin, Swift, Java, C# and Scala
    /// overloads (`add(Int)` / `add(String)`), whose ids the extractor mints
    /// from the name alone. A call from inside one declaration of such an
    /// identity to the same identity cannot be told from a call to its sibling
    /// overload without the call's arity.
    shared_identities: TrackedSet<(PathId, SymbolStrId)>,
    /// `(file, qualified name)` → the symbol that declares it, with the file
    /// path standing for "declared at file level".
    ///
    /// A bare `run()` can only reach what is in scope at the call site.
    /// `file_symbols` lists every symbol in the file, instance methods
    /// included, so matching a bare callee against it bound
    /// `def invoke(): run()` to `class C: def run(self)` — code that raises
    /// `NameError` — at DETERMINISTIC, and handed `C.run` a fabricated caller
    /// that shields it from the dead-code pass. Answering "what declares this"
    /// is what makes the scope test possible.
    symbol_parents: TrackedMap<(PathId, SymbolStrId), SymbolStrId>,
    /// `(file, parent scope, bare name)` → what that scope declares by that name.
    ///
    /// The inverse of `symbol_parents`, keyed so the lexical walk asks one
    /// question per scope. Scanning every same-named symbol of the corpus per
    /// scope made a bare read cost O(types sharing the name): 2,000 types each
    /// declaring `id` retired 10.8x the instructions of 2,000 distinct names.
    scope_children: ScopeChildren,
    #[serde(skip, default = "snapshot::default_go_modules")]
    go_modules: TrackedVec<GoModule>,
    /// Synthetic root `GoModule` prefix inferred from persisted extraction
    /// imports when `go_modules` was empty during `index_extractions`.
    /// Persisted in resolver snapshots so `read_snapshot` restores the exact
    /// same synthetic root module on incremental delta builds.
    synthetic_go_module_prefix: Option<String>,
    /// Whether `go_modules` was supplied for the snapshot currently indexed.
    ///
    /// `index_go_modules` and `index_extractions` are two calls that together
    /// describe one snapshot, and nothing forced them to stay in step: a
    /// `Resolver` reused for a second `index_extractions` kept the first
    /// snapshot's module prefixes and `replace` directives and resolved Go
    /// imports against them — at DETERMINISTIC. Clearing the modules inside
    /// `index_extractions` is not the fix: `devmap-cli` supplies them *first*
    /// (main.rs:1264-1265) and the in-crate Go fixture supplies them second, so
    /// an unconditional clear would break one order or the other.
    ///
    /// This flag makes the reset order-independent instead. Modules survive
    /// exactly one indexing pass; a second pass that was not given a fresh set
    /// resolves without module prefixes, which under-resolves Go imports rather
    /// than resolving them confidently against a stale map.
    #[serde(skip)]
    go_modules_fresh: bool,
    /// TypeScript / JavaScript project configs, deepest directory first: the
    /// `paths` / `baseUrl` mapping a non-relative specifier resolves through.
    #[serde(skip, default = "snapshot::default_ts_projects")]
    ts_projects: TrackedVec<TsProject>,
    /// The `go_modules_fresh` contract, for `ts_projects` and `ts_workspaces`.
    #[serde(skip)]
    ts_projects_fresh: bool,
    /// Workspace packages by the name an importer spells them, sorted by name.
    #[serde(skip, default = "snapshot::default_ts_workspaces")]
    ts_workspaces: TrackedVec<devmap_extract::workspaces::WorkspacePackage>,
    /// C# `.csproj` project manifests, deepest directory first.
    #[serde(skip, default = "snapshot::default_csharp_projects")]
    csharp_projects: TrackedVec<devmap_extract::CSharpProjectManifest>,
    /// The `go_modules_fresh` contract, for `csharp_projects`.
    #[serde(skip)]
    csharp_projects_fresh: bool,
    /// Where a declaration may have been lost to the parse
    /// ([`ParseOutcome::may_have_lost_declarations`]): the path of every such
    /// file, and for a `.go` file also `go:<directory>`, since a Go package's
    /// declarations are visible from every file in its directory. Read by
    /// [`Resolver::bare_name_miss`]: "nothing declares this name" is evidence
    /// only where every declaration that could be in scope was read.
    ///
    /// [`ParseOutcome::may_have_lost_declarations`]: devmap_extract::model::ParseOutcome::may_have_lost_declarations
    declaration_loss_scopes: TrackedSet<String>,
    /// `{file}:{type}:{field}` to the call shape that initializes a Kotlin
    /// property (`val clock = Clock.create()`), for a field no type annotation
    /// types: its type is what the factory declares it returns.
    field_initializers: TrackedMap<String, String>,
    /// Gradle module directories named by `settings.gradle(.kts)` `include`
    /// statements, repo-relative: each holds `src/<set>/{java,kotlin}` roots.
    #[serde(skip, default = "snapshot::default_gradle_module_dirs")]
    gradle_module_dirs: TrackedVec<String>,
    /// Composer manifests (`composer.json`), deepest directory first, carrying
    /// PSR-4 and PSR-0 namespace-prefix-to-directory mappings.
    #[serde(skip, default = "snapshot::default_composer_manifests")]
    composer_manifests: TrackedVec<devmap_extract::composer::ComposerManifest>,
    /// Checked-in protocol and schema contract artifacts collected by
    /// `devmap-extract` (`ProjectManifests::contracts`), materialized as
    /// synthetic `contract:<repo-relative-path>` boundary nodes.
    #[serde(skip, default = "snapshot::default_contracts")]
    contracts: TrackedVec<devmap_extract::ContractArtifact>,
    /// `(file, scope, name)` for every value a callable binds itself.
    ///
    /// `declared_types` can only answer for a binding that carries a *written
    /// type* — a Rust or Go signature — so the `LocalBinding` tier saw four
    /// calls on a repository that has roughly fifty. An untyped Python `cls`,
    /// a `let handler = |…|` invoked below its own definition, a locally bound
    /// helper: all genuinely local, all landing in the tier that means "possible
    /// defect". The extractor already computes the set per scope; this is the
    /// same fact, indexed for lookup.
    ///
    /// A set rather than a map, because the question is membership: this scope
    /// binds this name. Nothing here claims to know the value's *type*, so it
    /// can never feed dispatch, and no confidently-wrong edge can come out of it.
    scope_locals: TrackedSet<(PathId, SymbolStrId, SymbolStrId)>,
    /// Rust files whose payload predates the scope facts, and the reason each
    /// abstains (§13 Q1 ruling).
    #[serde(skip, default = "snapshot::default_rust_interim_files")]
    rust_interim_files: TrackedMap<String, &'static str>,
    /// Rungs switched off for this run by `DEVMAP_DISABLE_RUNG`, read once at
    /// construction. See [`RUNG_DISABLE_ENV`].
    #[serde(skip, default = "snapshot::default_disabled_rungs")]
    disabled_rungs: BTreeSet<String>,
    /// `(file, local)` for any variable/parameter name starting with ASCII
    /// uppercase so `Type::assoc_fn` skips triple-`format!` local checks when absent.
    uppercase_local_names: TrackedSet<(String, String)>,
    /// Slash-separated components in the deepest path this resolver indexed.
    max_indexed_path_depth: TrackedValue<usize>,
    /// File basename -> the one indexed file with that basename, or `None`
    /// when two or more share it.
    unique_basename: TrackedMap<SymbolStrId, Option<PathId>>,
    /// Lazily allocated language-specific table partitions.
    rust: Option<Box<RustTables>>,
    python: Option<Box<PythonTables>>,
    go: Option<Box<GoTables>>,
    jvm: Option<Box<JvmTables>>,
    swift: Option<Box<SwiftTables>>,
    svelte: Option<Box<SvelteTables>>,
    cpp: Option<Box<CppTables>>,
    /// Corpus-wide C# namespace, type, and member index for `using` / `using static`
    /// / `using Alias = ...` / enclosing-namespace lookup (`csharp_using.rs`).
    csharp_index: csharp_using::CSharpIndex,
    /// Corpus-wide PHP namespace, type, function, and member index
    /// (`php_namespace.rs`).
    php_index: php_namespace::PhpNamespaceIndex,
    /// Deterministic fingerprints for every populated index bucket, built at
    /// the end of [`Self::index_extractions`] and updated on post-index hooks.
    bucket_fingerprints: deps::BucketMap,
    /// Whether `bucket_fingerprints` has been built for the current snapshot.
    fingerprints_built: bool,
    /// Workspace executable binaries collected from `Cargo.toml` and Go `cmd/`
    /// entry packages, used by the post-resolution seam pass (`seams.rs`).
    #[serde(skip)]
    workspace_binaries: Vec<devmap_extract::WorkspaceBinary>,
    /// Deterministic asset-bundle output -> source-entry mappings collected
    /// from workspace build manifests, used by the post-resolution seam pass.
    #[serde(skip)]
    asset_bundles: Vec<devmap_extract::AssetBundleMapping>,
    /// Deterministic fingerprint of the manifests indexed via
    /// [`Self::index_project_manifests`], verified on snapshot load.
    manifests_fingerprint: u64,
    /// Lightweight per-file pre-flight validation digests for file-scoped delta updates.
    file_surface_digests: BTreeMap<String, snapshot::FileSurfaceDigest>,
}

impl Default for Resolver {
    fn default() -> Self {
        Self::new()
    }
}

/// The environment variable that switches resolution rungs off, for measuring
/// one rung's cost inside a single binary (a lane-alone perf gate): a comma-
/// separated list of rung names, read once when a [`Resolver`] is built.
///
/// A run with it set is **not a real run**. Whoever builds a store with it
/// must call [`Resolver::degraded_reason`] and mark the result `Partial` with
/// that reason, so a measurement store can never pass as a real one.
pub const RUNG_DISABLE_ENV: &str = "DEVMAP_DISABLE_RUNG";

/// The rungs that honour [`RUNG_DISABLE_ENV`].
pub const KNOWN_RUNGS: &[&str] = &["rust_type_path"];

/// The rung name of the Rust name-scope / type-path rung.
const RUST_TYPE_PATH_RUNG: &str = "rust_type_path";

impl Resolver {
    pub(super) fn rungs_disabled_by_env() -> BTreeSet<String> {
        std::env::var(RUNG_DISABLE_ENV)
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// Switch a rung off for this resolver, as [`RUNG_DISABLE_ENV`] does.
    pub fn disable_rung(&mut self, name: &str) {
        self.disabled_rungs.insert(name.to_string());
    }

    pub(super) fn rung_enabled(&self, name: &str) -> bool {
        !self.disabled_rungs.contains(name)
    }

    /// Why a store built by this resolver is not a real one, or `None` when no
    /// rung was switched off: one clause per rung, in name order.
    pub fn disabled_rungs_reason(&self) -> Option<String> {
        if self.disabled_rungs.is_empty() {
            return None;
        }
        let clauses: Vec<String> = self
            .disabled_rungs
            .iter()
            .map(|name| {
                let unknown = if KNOWN_RUNGS.contains(&name.as_str()) {
                    ""
                } else {
                    " (no such rung: nothing was disabled)"
                };
                format!("rung `{name}` disabled by `{RUNG_DISABLE_ENV}`{unknown}")
            })
            .collect();
        Some(clauses.join("; "))
    }

    /// Why a store built by this resolver is not a complete one, or `None`:
    /// a rung switched off ([`Self::disabled_rungs_reason`]), and Rust files
    /// whose payload predates the scope facts, which abstain on every type path
    /// until `devmap build --full` re-extracts them.
    pub fn degraded_reason(&self) -> Option<String> {
        let disabled = self.disabled_rungs_reason();
        if !self.rung_enabled(RUST_TYPE_PATH_RUNG) {
            return disabled;
        }
        let interim = (!self.rust_interim_files.is_empty()).then(|| {
            format!(
                "{} Rust file(s) carry payloads from before the Rust scope facts, so their \
                 `Type::f()` calls abstain until `devmap build --full` re-extracts them",
                self.rust_interim_files.len()
            )
        });
        match (disabled, interim) {
            (Some(rungs), Some(interim)) => Some(format!("{rungs}; {interim}")),
            (rungs, interim) => rungs.or(interim),
        }
    }

    pub fn new() -> Self {
        Self {
            interner: CorpusInterner::new(),
            interner_indexed_bytes: 0,
            symbol_index: TrackedMap::new(TableId::SymbolIndex),
            file_symbols: TrackedMap::new(TableId::FileSymbols),
            selector_symbols: TrackedMap::new(TableId::SelectorSymbols),
            entry_names: TrackedMap::new(TableId::EntryNames),
            files_by_dir: TrackedMap::new(TableId::FilesByDir),
            rust_manifest_crates: TrackedVec::new(TableId::RustManifestCrates),
            python_manifest_roots: TrackedVec::new(TableId::PythonManifestRoots),
            swift_targets: TrackedVec::new(TableId::SwiftTargets),
            unexported_symbols: TrackedSet::new(TableId::UnexportedSymbols),
            names_with_unexported: HashSet::new(),
            reexport_chains: TrackedMap::new(TableId::ReexportChains),
            ts_export_graph: TrackedMap::new(TableId::TsExportGraph),
            reexport_glob_cutoff: TrackedValue::new(TableId::ReexportGlobCutoff, None),
            default_exports: TrackedMap::new(TableId::DefaultExports),
            receiver_types: TrackedMap::new(TableId::ReceiverTypes),
            scoped_receiver_types: TrackedMap::new(TableId::ScopedReceiverTypes),
            poisoned_receiver_keys: TrackedSet::new(TableId::PoisonedReceiverKeys),
            type_methods: TrackedMap::new(TableId::TypeMethods),
            type_fields: TrackedMap::new(TableId::TypeFields),
            supertypes: TrackedMap::new(TableId::Supertypes),
            imported_names: BTreeSet::new(),
            subtypes: TrackedMap::new(TableId::Subtypes),
            ruby_mixin_includers: TrackedMap::new(TableId::RubyMixinIncluders),
            import_bindings: TrackedMap::new(TableId::ImportBindings),
            cstyle_included_files: TrackedMap::new(TableId::CstyleIncludedFiles),
            value_imports: TrackedMap::new(TableId::ValueImports),
            module_value_types: TrackedMap::new(TableId::ModuleValueTypes),
            inert_values: TrackedSet::new(TableId::InertValues),
            star_export_files: TrackedSet::new(TableId::StarExportFiles),
            module_value_members: TrackedMap::new(TableId::ModuleValueMembers),
            js_objects: TrackedMap::new(TableId::JsObjects),
            return_types: TrackedMap::new(TableId::ReturnTypes),
            module_value_factories: TrackedMap::new(TableId::ModuleValueFactories),
            declared_types: TrackedMap::new(TableId::DeclaredTypes),
            external_imports: TrackedMap::new(TableId::ExternalImports),
            unindexed_local_imports: TrackedMap::new(TableId::UnindexedLocalImports),
            external_module_roots: TrackedMap::new(TableId::ExternalModuleRoots),
            local_module_roots: TrackedMap::new(TableId::LocalModuleRoots),
            qualified_names: TrackedMap::new(TableId::QualifiedNames),
            shared_identities: TrackedSet::new(TableId::SharedIdentities),
            symbol_parents: TrackedMap::new(TableId::SymbolParents),
            scope_children: TrackedMap::new(TableId::ScopeChildren),
            go_modules: TrackedVec::new(TableId::GoModules),
            synthetic_go_module_prefix: None,
            go_modules_fresh: false,
            ts_projects: TrackedVec::new(TableId::TsProjects),
            ts_projects_fresh: false,
            ts_workspaces: TrackedVec::new(TableId::TsWorkspaces),
            csharp_projects: TrackedVec::new(TableId::CSharpProjects),
            csharp_projects_fresh: false,
            declaration_loss_scopes: TrackedSet::new(TableId::DeclarationLossScopes),
            field_initializers: TrackedMap::new(TableId::FieldInitializers),
            gradle_module_dirs: TrackedVec::new(TableId::GradleModuleDirs),
            composer_manifests: TrackedVec::new(TableId::ComposerManifests),
            contracts: TrackedVec::new(TableId::Contracts),
            scope_locals: TrackedSet::new(TableId::ScopeLocals),
            rust_interim_files: TrackedMap::new(TableId::RustInterimFiles),
            disabled_rungs: Self::rungs_disabled_by_env(),
            uppercase_local_names: TrackedSet::new(TableId::UppercaseLocalNames),
            max_indexed_path_depth: TrackedValue::new(TableId::MaxIndexedPathDepth, 0),
            unique_basename: TrackedMap::new(TableId::UniqueBasename),
            rust: None,
            python: None,
            go: None,
            jvm: None,
            swift: None,
            svelte: None,
            cpp: None,
            structural_types: TrackedMap::new(TableId::StructuralTypes),
            structural_aliases_by_name: TrackedMap::new(TableId::StructuralAliasesByName),
            csharp_index: csharp_using::CSharpIndex::default(),
            php_index: php_namespace::PhpNamespaceIndex::default(),
            bucket_fingerprints: deps::BucketMap::default(),
            fingerprints_built: false,
            workspace_binaries: Vec::new(),
            asset_bundles: Vec::new(),
            manifests_fingerprint: 0,
            file_surface_digests: BTreeMap::new(),
        }
    }

    fn rust_mut(&mut self) -> &mut RustTables {
        self.rust.get_or_insert_with(|| Box::new(RustTables::new()))
    }

    fn python_mut(&mut self) -> &mut PythonTables {
        self.python
            .get_or_insert_with(|| Box::new(PythonTables::new()))
    }

    fn go_mut(&mut self) -> &mut GoTables {
        self.go.get_or_insert_with(|| Box::new(GoTables::new()))
    }

    fn jvm_mut(&mut self) -> &mut JvmTables {
        self.jvm.get_or_insert_with(|| Box::new(JvmTables::new()))
    }

    fn swift_mut(&mut self) -> &mut SwiftTables {
        self.swift
            .get_or_insert_with(|| Box::new(SwiftTables::new()))
    }

    fn svelte_mut(&mut self) -> &mut SvelteTables {
        self.svelte
            .get_or_insert_with(|| Box::new(SvelteTables::new()))
    }

    fn cpp_mut(&mut self) -> &mut CppTables {
        self.cpp.get_or_insert_with(|| Box::new(CppTables::new()))
    }

    fn rust_module_graph(&self) -> &rust_site_scope::RustModuleGraph {
        static EMPTY: std::sync::OnceLock<rust_site_scope::RustModuleGraph> =
            std::sync::OnceLock::new();
        self.rust.as_deref().map_or_else(
            || EMPTY.get_or_init(rust_site_scope::RustModuleGraph::default),
            |r| &r.rust_module_graph,
        )
    }

    /// Returns `true` if the lazily allocated table container for `group` is
    /// currently resident in memory.
    pub fn has_language_tables(&self, group: LangTableGroup) -> bool {
        match group {
            LangTableGroup::Rust => self.rust.is_some(),
            LangTableGroup::Python => self.python.is_some(),
            LangTableGroup::Go => self.go.is_some(),
            LangTableGroup::Jvm => self.jvm.is_some(),
            LangTableGroup::Swift => self.swift.is_some(),
            LangTableGroup::Svelte => self.svelte.is_some(),
            LangTableGroup::Cpp => self.cpp.is_some(),
        }
    }

    /// Drops the lazily allocated table container for `group` to reclaim RAM
    /// once Stage 2 has resolved the last chunk containing files of that
    /// language. Returns `true` if a container was actually dropped.
    pub fn drop_language_tables(&mut self, group: LangTableGroup) -> bool {
        match group {
            LangTableGroup::Rust => self.rust.take().is_some(),
            LangTableGroup::Python => self.python.take().is_some(),
            LangTableGroup::Go => self.go.take().is_some(),
            LangTableGroup::Jvm => self.jvm.take().is_some(),
            LangTableGroup::Swift => self.swift.take().is_some(),
            LangTableGroup::Svelte => self.svelte.take().is_some(),
            LangTableGroup::Cpp => self.cpp.take().is_some(),
        }
    }

    /// Returns `true` iff every recorded `(bucket_id, fingerprint)` pair in
    /// `deps` matches this resolver's current index snapshot.
    pub fn dependencies_match(&self, deps: &[(u64, u64)]) -> bool {
        deps.iter()
            .all(|&(bucket_id, expected)| self.bucket_fingerprint(bucket_id) == expected)
    }

    #[inline]
    pub(super) fn bucket_fingerprint(&self, bucket_id: u64) -> u64 {
        self.bucket_fingerprints
            .get(&bucket_id)
            .copied()
            .unwrap_or(deps::ABSENT_FINGERPRINT)
    }

    /// Computes deterministic per-bucket and whole-table fingerprints for every
    /// index table in this resolver.
    pub(super) fn refresh_bucket_fingerprints(&mut self) {
        let mut out = deps::BucketMap::default();
        self.symbol_index
            .write_interned_fingerprints(&self.interner, &mut out);
        self.file_symbols
            .write_interned_fingerprints(&self.interner, &mut out);
        self.selector_symbols.write_fingerprints(&mut out);
        self.entry_names.write_fingerprints(&mut out);
        self.files_by_dir
            .write_interned_fingerprints(&self.interner, &mut out);
        self.rust_manifest_crates.write_debug_fingerprint(&mut out);
        self.python_manifest_roots.write_debug_fingerprint(&mut out);
        self.swift_targets.write_debug_fingerprint(&mut out);
        self.unexported_symbols
            .write_interned_fingerprints(&self.interner, &mut out);
        self.reexport_chains
            .write_interned_fingerprints(&self.interner, &mut out);
        self.ts_export_graph.write_fingerprints(&mut out);
        self.reexport_glob_cutoff.write_debug_fingerprint(&mut out);
        self.default_exports.write_fingerprints(&mut out);
        self.receiver_types
            .write_interned_fingerprints(&self.interner, &mut out);
        self.scoped_receiver_types
            .write_interned_fingerprints(&self.interner, &mut out);
        self.poisoned_receiver_keys
            .write_interned_fingerprints(&self.interner, &mut out);
        self.type_methods
            .write_interned_fingerprints(&self.interner, &mut out);
        self.type_fields
            .write_interned_fingerprints(&self.interner, &mut out);
        self.supertypes.write_fingerprints(&mut out);
        self.subtypes.write_fingerprints(&mut out);
        self.ruby_mixin_includers.write_fingerprints(&mut out);
        self.import_bindings
            .write_interned_fingerprints(&self.interner, &mut out);
        self.cstyle_included_files.write_fingerprints(&mut out);
        self.value_imports
            .write_interned_fingerprints(&self.interner, &mut out);
        self.module_value_types.write_fingerprints(&mut out);
        self.inert_values.write_fingerprints(&mut out);
        self.star_export_files.write_fingerprints(&mut out);
        self.module_value_members.write_fingerprints(&mut out);
        self.js_objects.write_fingerprints(&mut out);
        self.return_types
            .write_interned_fingerprints(&self.interner, &mut out);
        self.module_value_factories.write_fingerprints(&mut out);
        self.declared_types
            .write_interned_fingerprints(&self.interner, &mut out);
        self.external_imports
            .write_interned_fingerprints(&self.interner, &mut out);
        self.unindexed_local_imports
            .write_interned_fingerprints(&self.interner, &mut out);
        self.external_module_roots.write_fingerprints(&mut out);
        self.local_module_roots.write_fingerprints(&mut out);
        self.qualified_names
            .write_interned_fingerprints(&self.interner, &mut out);
        self.shared_identities
            .write_interned_fingerprints(&self.interner, &mut out);
        self.symbol_parents
            .write_interned_fingerprints(&self.interner, &mut out);
        self.scope_children
            .write_interned_fingerprints(&self.interner, &mut out);
        self.go_modules.write_debug_fingerprint(&mut out);
        self.ts_projects.write_debug_fingerprint(&mut out);
        self.ts_workspaces.write_debug_fingerprint(&mut out);
        self.csharp_projects.write_debug_fingerprint(&mut out);
        self.declaration_loss_scopes.write_fingerprints(&mut out);
        self.field_initializers.write_fingerprints(&mut out);
        self.gradle_module_dirs.write_debug_fingerprint(&mut out);
        self.composer_manifests.write_debug_fingerprint(&mut out);
        self.contracts.write_debug_fingerprint(&mut out);
        self.scope_locals
            .write_interned_fingerprints(&self.interner, &mut out);
        self.rust_interim_files.write_fingerprints(&mut out);
        self.uppercase_local_names.write_fingerprints(&mut out);
        self.max_indexed_path_depth
            .write_debug_fingerprint(&mut out);
        self.unique_basename
            .write_interned_fingerprints(&self.interner, &mut out);
        self.structural_types.write_fingerprints(&mut out);
        self.structural_aliases_by_name.write_fingerprints(&mut out);
        self.csharp_index.write_fingerprints(&mut out);
        self.php_index.write_fingerprints(&mut out);

        // Language-specific boxed tables: write empty fingerprints for scalar/model
        // buckets when a language box is absent so fingerprints match an empty box.
        if let Some(rust) = self.rust.as_deref() {
            rust.write_fingerprints(&self.interner, &mut out);
        } else {
            RustTables::write_empty_fingerprints(&mut out);
        }
        if let Some(python) = self.python.as_deref() {
            python.write_fingerprints(&mut out);
        }
        if let Some(go) = self.go.as_deref() {
            go.write_fingerprints(&mut out);
        } else {
            GoTables::write_empty_fingerprints(&mut out);
        }
        if let Some(jvm) = self.jvm.as_deref() {
            jvm.write_fingerprints(&mut out);
        } else {
            JvmTables::write_empty_fingerprints(&mut out);
        }
        if let Some(swift) = self.swift.as_deref() {
            swift.write_fingerprints(&mut out);
        }
        if let Some(svelte) = self.svelte.as_deref() {
            svelte.write_fingerprints(&mut out);
        }
        if let Some(cpp) = self.cpp.as_deref() {
            cpp.write_fingerprints(&mut out);
        } else {
            CppTables::write_empty_fingerprints(&mut out);
        }

        self.bucket_fingerprints = out;
        self.fingerprints_built = true;
    }
}

/// The package a Go file declares: its extracted `package` clause, and `None`
/// when the extractor read none.
pub fn go_package_name_of(ext: &Extraction) -> Option<String> {
    ext.go_package.clone().filter(|pkg| !pkg.is_empty())
}

mod contracts;
pub use contracts::{contract_node_edges, contract_node_id, CONTRACT_NODE_PREFIX};

mod value_types;

mod ts_chain_types;
mod ts_export_graph;
mod ts_mapping;

mod call_chain;
mod receiver_types;

mod unresolved;

mod index;

mod resolve_all;
pub use resolve_all::{
    resolution_reuse_dir_name, sort_file_unresolved, ChunkFileOutput, DeltaResolutionPatch,
    ResolutionBudgetUsage, ResolutionChunkSink, ResolutionEdgesSnapshot, ResolutionMetaSnapshot,
    ResolutionStateSnapshot, ResolveReuse, ReuseBudgetReceipt, ReusedFileResolution,
    StreamedResolutionError, StreamedResolutionSummary, DEFAULT_RESOLUTION_CHUNK_SIZE,
    RESOLUTION_REUSE_EPOCH, RESOLUTION_REUSE_FORMAT,
};

mod candidates;

mod cpp_using;
mod csharp_using;
mod php_namespace;

mod rust_modules;
mod rust_type_route;

mod rust_site_scope;
use rust_site_scope::{RustOrigin, Site};

mod scope;

mod implicit_receiver;

mod dispatch;
mod go_variants;
pub use go_variants::GoVariantDeclarations;

mod imports;
pub use imports::{go_import, GoImport};

mod references;

mod seams;
pub use seams::SeamIndexState;

mod import_path;
use import_path::{ImportMatchKind, ResolvedImportTarget};

mod java_routes;
mod jvm_imports;
mod jvm_tables;
pub use jvm_tables::{DeclId, Doubt, JvmDecl, Owner, Package, Placement, Receiver};

mod names;
pub use names::{NameSite, NameVerdict, Namespace};

#[cfg(all(test, feature = "parse"))]
mod jvm_tables_tests;

#[cfg(all(test, feature = "parse"))]
mod jvm_names_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod import_resolution_tests;

#[cfg(test)]
mod ladder_tests;

#[cfg(test)]
mod parallel_sort_tests;

#[cfg(test)]
mod reference_resolution_tests;

#[cfg(all(test, feature = "parse"))]
mod published_tests;

#[cfg(all(test, feature = "parse"))]
mod interned_reads_tests;
