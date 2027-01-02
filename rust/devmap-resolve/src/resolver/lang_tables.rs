//! Lazily allocated language-specific table containers for [`Resolver`].
//!
//! Each container is stored on [`Resolver`] as `Option<Box<...Tables>>` so a
//! single-language build only allocates the tables for languages present in
//! the corpus, and Stage 2 can drop a language's tables as soon as its last
//! chunk finishes resolving.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use devmap_extract::Extraction;

use super::deps::{self, TableId, TrackedMap, TrackedSet, TrackedValue};
use super::{
    cpp_using, gotypes::GoModel, jvm_imports, jvm_tables, names, rust_site_scope, JvmDecl,
    PackageDecl, PathId, PySearchPath, PythonImportBind, RustLocalSummary, ScopedImportBindings,
    SymbolStrId,
};

/// Language table partition on [`Resolver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LangTableGroup {
    Rust = 0,
    Python = 1,
    Go = 2,
    Jvm = 3,
    Swift = 4,
    Svelte = 5,
    Cpp = 6,
}

impl LangTableGroup {
    pub const COUNT: usize = 7;

    pub const ALL: [Self; Self::COUNT] = [
        Self::Rust,
        Self::Python,
        Self::Go,
        Self::Jvm,
        Self::Swift,
        Self::Svelte,
        Self::Cpp,
    ];

    #[inline]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// Returns the language table group that owns tables required while
    /// resolving `ext`, if any.
    pub fn for_extraction(ext: &Extraction) -> Option<Self> {
        match ext.language.as_str() {
            "rust" => Some(Self::Rust),
            "python" => Some(Self::Python),
            "go" => Some(Self::Go),
            "java" | "kotlin" | "scala" => Some(Self::Jvm),
            "swift" => Some(Self::Swift),
            "svelte" => Some(Self::Svelte),
            "cpp" | "c" | "objc" | "cuda" => Some(Self::Cpp),
            _ => {
                if ext.file_path.ends_with(".svelte") {
                    Some(Self::Svelte)
                } else {
                    None
                }
            }
        }
    }

    /// Returns `true` if `ext` populates any table inside [`SvelteTables`]
    /// (including `.ts`/`.js` files that define Svelte stores).
    pub fn extraction_populates_svelte(ext: &Extraction) -> bool {
        ext.language == "svelte"
            || ext.file_path.ends_with(".svelte")
            || !ext.svelte_store_payloads.is_empty()
    }
}

/// Rust-only resolver tables, lazily allocated when Rust files are indexed.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct RustTables {
    pub(super) rust_crate_roots: TrackedMap<String, Option<String>>,
    pub(super) rust_crate_dep_roots: TrackedMap<String, BTreeMap<String, Option<String>>>,
    pub(super) rust_declared_roots: TrackedMap<String, BTreeSet<String>>,
    pub(super) rust_declared_libs: TrackedMap<String, String>,
    pub(super) rust_signatures: TrackedMap<(String, String), String>,
    pub(super) rust_restricted_reexports: TrackedMap<String, rust_site_scope::RustRestrictedHop>,
    pub(super) rust_restricted_module_globs:
        TrackedMap<String, Vec<rust_site_scope::RustRestrictedGlobTarget>>,
    pub(super) rust_glob_collisions: TrackedSet<String>,
    pub(super) rust_restricted_claims: TrackedSet<String>,
    pub(super) rust_demoted_chains: TrackedMap<String, rust_site_scope::RustRestrictedHop>,
    pub(super) rust_module_globs: TrackedMap<String, Vec<String>>,
    pub(super) rust_opaque_publishers: TrackedSet<String>,
    pub(super) rust_crate_macros: TrackedMap<String, rust_site_scope::CrateMacros>,
    pub(super) rust_crate_of_file: TrackedMap<String, String>,
    pub(super) rust_glob_names: TrackedMap<(String, usize), rust_site_scope::GlobNames>,
    pub(super) rust_module_graph: rust_site_scope::RustModuleGraph,
    pub(super) rust_scope_globs: TrackedMap<String, Vec<String>>,
    pub(super) rust_scope_named: TrackedMap<String, Vec<(String, String)>>,
    pub(super) rust_cargo_external_roots: TrackedMap<String, BTreeSet<String>>,
    pub(super) rust_declared_method_names: TrackedSet<String>,
    pub(super) rust_inline_modules: TrackedMap<String, BTreeSet<String>>,
    pub(super) rust_site_scope: TrackedMap<String, rust_site_scope::RustFileScope>,
    pub(super) rust_import_targets: TrackedMap<(String, usize, String), (String, String)>,
    pub(super) rust_cfg_bodies: TrackedSet<(String, String)>,
    pub(super) rust_method_impls:
        TrackedMap<(String, String, String), Vec<rust_site_scope::RustImplRecord>>,
    pub(super) rust_impl_row_files: TrackedSet<String>,
    pub(super) rust_aliased_names: TrackedSet<String>,
    pub(super) rust_deref_targets: TrackedMap<String, Option<String>>,
    pub(super) rust_blanket_methods: TrackedMap<String, Vec<(String, String)>>,
    pub(super) rust_item_macro_names: TrackedMap<String, Vec<String>>,
    pub(super) rust_slice_impl_types: TrackedValue<BTreeSet<String>>,
    pub(super) rust_local_bindings:
        TrackedMap<(PathId, SymbolStrId, SymbolStrId), Vec<(usize, RustLocalSummary)>>,
}

impl RustTables {
    pub(super) fn new() -> Self {
        Self {
            rust_crate_roots: TrackedMap::new(TableId::RustCrateRoots),
            rust_crate_dep_roots: TrackedMap::new(TableId::RustCrateDepRoots),
            rust_declared_roots: TrackedMap::new(TableId::RustDeclaredRoots),
            rust_declared_libs: TrackedMap::new(TableId::RustDeclaredLibs),
            rust_signatures: TrackedMap::new(TableId::RustSignatures),
            rust_restricted_reexports: TrackedMap::new(TableId::RustRestrictedReexports),
            rust_restricted_module_globs: TrackedMap::new(TableId::RustRestrictedModuleGlobs),
            rust_glob_collisions: TrackedSet::new(TableId::RustGlobCollisions),
            rust_restricted_claims: TrackedSet::new(TableId::RustRestrictedClaims),
            rust_demoted_chains: TrackedMap::new(TableId::RustDemotedChains),
            rust_module_globs: TrackedMap::new(TableId::RustModuleGlobs),
            rust_opaque_publishers: TrackedSet::new(TableId::RustOpaquePublishers),
            rust_crate_macros: TrackedMap::new(TableId::RustCrateMacros),
            rust_crate_of_file: TrackedMap::new(TableId::RustCrateOfFile),
            rust_glob_names: TrackedMap::new(TableId::RustGlobNames),
            rust_module_graph: rust_site_scope::RustModuleGraph::default(),
            rust_scope_globs: TrackedMap::new(TableId::RustScopeGlobs),
            rust_scope_named: TrackedMap::new(TableId::RustScopeNamed),
            rust_cargo_external_roots: TrackedMap::new(TableId::RustCargoExternalRoots),
            rust_declared_method_names: TrackedSet::new(TableId::RustDeclaredMethodNames),
            rust_inline_modules: TrackedMap::new(TableId::RustInlineModules),
            rust_site_scope: TrackedMap::new(TableId::RustSiteScope),
            rust_import_targets: TrackedMap::new(TableId::RustImportTargets),
            rust_cfg_bodies: TrackedSet::new(TableId::RustCfgBodies),
            rust_method_impls: TrackedMap::new(TableId::RustMethodImpls),
            rust_impl_row_files: TrackedSet::new(TableId::RustImplRowFiles),
            rust_aliased_names: TrackedSet::new(TableId::RustAliasedNames),
            rust_deref_targets: TrackedMap::new(TableId::RustDerefTargets),
            rust_blanket_methods: TrackedMap::new(TableId::RustBlanketMethods),
            rust_item_macro_names: TrackedMap::new(TableId::RustItemMacroNames),
            rust_slice_impl_types: TrackedValue::new(TableId::RustSliceImplTypes, BTreeSet::new()),
            rust_local_bindings: TrackedMap::new(TableId::RustLocalBindings),
        }
    }

    pub(super) fn write_fingerprints(
        &self,
        interner: &super::CorpusInterner,
        out: &mut deps::BucketMap,
    ) {
        self.rust_crate_roots.write_fingerprints(out);
        self.rust_crate_dep_roots.write_fingerprints(out);
        self.rust_declared_roots.write_fingerprints(out);
        self.rust_declared_libs.write_fingerprints(out);
        self.rust_signatures.write_fingerprints(out);
        self.rust_restricted_reexports.write_fingerprints(out);
        self.rust_restricted_module_globs.write_fingerprints(out);
        self.rust_glob_collisions.write_fingerprints(out);
        self.rust_restricted_claims.write_fingerprints(out);
        self.rust_demoted_chains.write_fingerprints(out);
        self.rust_module_globs.write_fingerprints(out);
        self.rust_opaque_publishers.write_fingerprints(out);
        self.rust_crate_macros.write_fingerprints(out);
        self.rust_crate_of_file.write_fingerprints(out);
        self.rust_glob_names.write_fingerprints(out);
        self.rust_module_graph.write_fingerprints(out);
        self.rust_scope_globs.write_fingerprints(out);
        self.rust_scope_named.write_fingerprints(out);
        self.rust_cargo_external_roots.write_fingerprints(out);
        self.rust_declared_method_names.write_fingerprints(out);
        self.rust_inline_modules.write_fingerprints(out);
        self.rust_site_scope.write_fingerprints(out);
        self.rust_import_targets.write_fingerprints(out);
        self.rust_cfg_bodies.write_fingerprints(out);
        self.rust_method_impls.write_fingerprints(out);
        self.rust_impl_row_files.write_fingerprints(out);
        self.rust_aliased_names.write_fingerprints(out);
        self.rust_deref_targets.write_fingerprints(out);
        self.rust_blanket_methods.write_fingerprints(out);
        self.rust_item_macro_names.write_fingerprints(out);
        self.rust_slice_impl_types.write_debug_fingerprint(out);
        self.rust_local_bindings
            .write_interned_fingerprints(interner, out);
    }

    pub(super) fn write_empty_fingerprints(out: &mut deps::BucketMap) {
        rust_site_scope::RustModuleGraph::default().write_fingerprints(out);
        TrackedValue::new(TableId::RustSliceImplTypes, BTreeSet::<String>::new())
            .write_debug_fingerprint(out);
    }
}

/// Python-only resolver tables, lazily allocated when Python files are indexed.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct PythonTables {
    pub(super) py_files_by_name: TrackedMap<String, Vec<String>>,
    pub(super) path_module_bindings: TrackedMap<String, BTreeMap<(Option<String>, String), String>>,
    pub(super) py_search_dirs: TrackedMap<String, PySearchPath>,
    pub(super) py_package_parents: TrackedMap<String, BTreeSet<String>>,
    pub(super) python_bases: TrackedMap<(String, String), Vec<String>>,
    pub(super) python_import_binds:
        TrackedMap<String, BTreeMap<String, BTreeSet<PythonImportBind>>>,
    pub(super) python_decorated: TrackedSet<(String, String)>,
    pub(super) python_class_enclosers: TrackedMap<(String, String), Vec<(String, bool)>>,
    pub(super) python_dynamic_all: TrackedSet<String>,
    pub(super) python_scoped_import_bindings: ScopedImportBindings,
    pub(super) python_ambiguous_scoped_imports: TrackedSet<(String, String)>,
    pub(super) py_facts_extracted: TrackedSet<String>,
    pub(super) py_local_rebindings: TrackedSet<(String, String, String)>,
    pub(super) py_multi_bound_locals: TrackedSet<(String, String, String)>,
    pub(super) py_callable_params: TrackedSet<(String, String, String)>,
    pub(super) py_attr_assigns: TrackedMap<(String, String, String), Vec<(String, String)>>,
    #[allow(clippy::type_complexity)]
    pub(super) py_tuple_unpacks: TrackedMap<(String, String, String), Vec<(String, usize, usize)>>,
    pub(super) py_return_shapes:
        TrackedMap<(String, String), Vec<devmap_extract::model::PyReturnFact>>,
    pub(super) py_fixtures: TrackedMap<(String, String), Vec<String>>,
    pub(super) py_fixture_functions: TrackedSet<(String, String)>,
    pub(super) py_parametrized_params: TrackedMap<(String, String), (BTreeSet<String>, bool)>,
}

impl PythonTables {
    pub(super) fn new() -> Self {
        Self {
            py_files_by_name: TrackedMap::new(TableId::PyFilesByName),
            path_module_bindings: TrackedMap::new(TableId::PathModuleBindings),
            py_search_dirs: TrackedMap::new(TableId::PySearchDirs),
            py_package_parents: TrackedMap::new(TableId::PyPackageParents),
            python_bases: TrackedMap::new(TableId::PythonBases),
            python_import_binds: TrackedMap::new(TableId::PythonImportBinds),
            python_decorated: TrackedSet::new(TableId::PythonDecorated),
            python_class_enclosers: TrackedMap::new(TableId::PythonClassEnclosers),
            python_dynamic_all: TrackedSet::new(TableId::PythonDynamicAll),
            python_scoped_import_bindings: TrackedMap::new(TableId::PythonScopedImportBindings),
            python_ambiguous_scoped_imports: TrackedSet::new(TableId::PythonAmbiguousScopedImports),
            py_facts_extracted: TrackedSet::new(TableId::PyFactsExtracted),
            py_local_rebindings: TrackedSet::new(TableId::PyLocalRebindings),
            py_multi_bound_locals: TrackedSet::new(TableId::PyMultiBoundLocals),
            py_callable_params: TrackedSet::new(TableId::PyCallableParams),
            py_attr_assigns: TrackedMap::new(TableId::PyAttrAssigns),
            py_tuple_unpacks: TrackedMap::new(TableId::PyTupleUnpacks),
            py_return_shapes: TrackedMap::new(TableId::PyReturnShapes),
            py_fixtures: TrackedMap::new(TableId::PyFixtures),
            py_fixture_functions: TrackedSet::new(TableId::PyFixtureFunctions),
            py_parametrized_params: TrackedMap::new(TableId::PyParametrizedParams),
        }
    }

    pub(super) fn write_fingerprints(&self, out: &mut deps::BucketMap) {
        self.py_files_by_name.write_fingerprints(out);
        self.path_module_bindings.write_fingerprints(out);
        self.py_search_dirs.write_fingerprints(out);
        self.py_package_parents.write_fingerprints(out);
        self.python_bases.write_fingerprints(out);
        self.python_import_binds.write_fingerprints(out);
        self.python_decorated.write_fingerprints(out);
        self.python_class_enclosers.write_fingerprints(out);
        self.python_dynamic_all.write_fingerprints(out);
        self.python_scoped_import_bindings.write_fingerprints(out);
        self.python_ambiguous_scoped_imports.write_fingerprints(out);
        self.py_facts_extracted.write_fingerprints(out);
        self.py_local_rebindings.write_fingerprints(out);
        self.py_multi_bound_locals.write_fingerprints(out);
        self.py_callable_params.write_fingerprints(out);
        self.py_attr_assigns.write_fingerprints(out);
        self.py_tuple_unpacks.write_fingerprints(out);
        self.py_return_shapes.write_fingerprints(out);
        self.py_fixtures.write_fingerprints(out);
        self.py_fixture_functions.write_fingerprints(out);
        self.py_parametrized_params.write_fingerprints(out);
    }
}

/// Go-only resolver tables, lazily allocated when Go files are indexed.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct GoTables {
    pub(super) go_package_by_file: TrackedMap<String, String>,
    pub(super) go_package_symbols: TrackedMap<(String, String, String), Vec<PackageDecl>>,
    pub(super) go_package_methods: TrackedMap<(String, String, String), Vec<(String, String)>>,
    pub(super) go_package_member_vetoes: TrackedSet<(String, String, String)>,
    pub(super) go_package_dirs_unvouched: TrackedSet<String>,
    pub(super) go_dirs_incomplete_on_disk: BTreeSet<String>,
    pub(super) go_constrained_files: TrackedSet<String>,
    pub(super) go_model: GoModel,
}

impl GoTables {
    pub(super) fn new() -> Self {
        Self {
            go_package_by_file: TrackedMap::new(TableId::GoPackageByFile),
            go_package_symbols: TrackedMap::new(TableId::GoPackageSymbols),
            go_package_methods: TrackedMap::new(TableId::GoPackageMethods),
            go_package_member_vetoes: TrackedSet::new(TableId::GoPackageMemberVetoes),
            go_package_dirs_unvouched: TrackedSet::new(TableId::GoPackageDirsUnvouched),
            go_dirs_incomplete_on_disk: BTreeSet::new(),
            go_constrained_files: TrackedSet::new(TableId::GoConstrainedFiles),
            go_model: GoModel::default(),
        }
    }

    pub(super) fn write_fingerprints(&self, out: &mut deps::BucketMap) {
        self.go_package_by_file.write_fingerprints(out);
        self.go_package_symbols.write_fingerprints(out);
        self.go_package_methods.write_fingerprints(out);
        self.go_package_member_vetoes.write_fingerprints(out);
        self.go_package_dirs_unvouched.write_fingerprints(out);
        self.go_constrained_files.write_fingerprints(out);
        self.go_model.write_fingerprints(out);
    }

    pub(super) fn write_empty_fingerprints(out: &mut deps::BucketMap) {
        GoModel::default().write_fingerprints(out);
    }
}

/// JVM (Java / Kotlin / Scala) resolver tables, lazily allocated when JVM files are indexed.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct JvmTables {
    pub(super) jvm_package_by_file: TrackedMap<String, String>,
    pub(super) kotlin_fn_facts: TrackedMap<(String, String), devmap_extract::model::KotlinFnFact>,
    pub(super) kotlin_binding_type_args:
        TrackedMap<(String, String, String), devmap_extract::model::KotlinCallTypeArg>,
    pub(super) jvm_package_symbols: TrackedMap<(String, String), BTreeSet<String>>,
    pub(super) jvm_decl_by_fqn: jvm_tables::FxMap<String, jvm_tables::RowList>,
    pub(super) jvm_decl_rows: Vec<JvmDecl>,
    pub(super) jvm_decl_index: HashMap<Arc<str>, jvm_tables::FxMap<Arc<str>, usize>>,
    pub(super) jvm_unsure_packages: TrackedSet<String>,
    pub(super) jvm_file_types: HashMap<Arc<str>, Vec<usize>>,
    pub(super) jvm_known_packages: HashSet<String>,
    pub(super) jvm_local_decls: HashMap<Arc<str>, Vec<jvm_tables::LocalDecl>>,
    pub(super) jvm_heritage: HashMap<usize, Vec<(String, usize)>>,
    pub(super) jvm_qualified_types: HashMap<Arc<str>, Vec<jvm_tables::QualifiedType>>,
    pub(super) jvm_imports: HashMap<Arc<str>, jvm_imports::FileImports>,
    pub(super) jvm_type_params: HashMap<Arc<str>, Vec<devmap_extract::model::JavaTypeParam>>,
    pub(super) jvm_ctor_type_spans: HashMap<Arc<str>, Vec<devmap_extract::model::JavaCtorTypeSpan>>,
    pub(super) jvm_pre_qualifier_files: HashSet<Arc<str>>,
    pub(super) jvm_pre_qualifier_adjacent: HashMap<Arc<str>, Vec<(usize, usize)>>,
    pub(super) jvm_files_with_java_facts: HashSet<Arc<str>>,
    pub(super) jvm_static_receiver_sites: HashMap<Arc<str>, Vec<usize>>,
    #[serde(skip)]
    pub(super) name_memo: Mutex<HashMap<names::MemoKey, names::MemoEntry>>,
    pub(super) jvm_members: jvm_tables::FxMap<(usize, String), jvm_tables::RowList>,
}

impl JvmTables {
    pub(super) fn new() -> Self {
        Self {
            jvm_package_by_file: TrackedMap::new(TableId::JvmPackageByFile),
            kotlin_fn_facts: TrackedMap::new(TableId::KotlinFnFacts),
            kotlin_binding_type_args: TrackedMap::new(TableId::KotlinBindingTypeArgs),
            jvm_package_symbols: TrackedMap::new(TableId::JvmPackageSymbols),
            jvm_decl_by_fqn: Default::default(),
            jvm_decl_rows: Vec::new(),
            jvm_decl_index: HashMap::new(),
            jvm_unsure_packages: TrackedSet::new(TableId::JvmUnsurePackages),
            jvm_file_types: HashMap::new(),
            jvm_known_packages: HashSet::new(),
            jvm_local_decls: HashMap::new(),
            jvm_heritage: HashMap::new(),
            jvm_qualified_types: HashMap::new(),
            jvm_imports: HashMap::new(),
            jvm_type_params: HashMap::new(),
            jvm_ctor_type_spans: HashMap::new(),
            jvm_pre_qualifier_files: HashSet::new(),
            jvm_pre_qualifier_adjacent: HashMap::new(),
            jvm_files_with_java_facts: HashSet::new(),
            jvm_static_receiver_sites: HashMap::new(),
            name_memo: Mutex::new(HashMap::new()),
            jvm_members: Default::default(),
        }
    }

    pub(super) fn write_fingerprints(&self, out: &mut deps::BucketMap) {
        self.jvm_package_by_file.write_fingerprints(out);
        self.kotlin_fn_facts.write_fingerprints(out);
        self.kotlin_binding_type_args.write_fingerprints(out);
        self.jvm_package_symbols.write_fingerprints(out);
        self.jvm_unsure_packages.write_fingerprints(out);
        self.write_jvm_tables_fingerprint(out);
    }

    pub(super) fn write_empty_fingerprints(out: &mut deps::BucketMap) {
        Self::new().write_jvm_tables_fingerprint(out);
    }

    pub(super) fn write_jvm_tables_fingerprint(&self, out: &mut deps::BucketMap) {
        use deps::Fingerprint as _;
        use std::hash::Hash as _;
        let mut h = deps::DetHasher::new();
        self.jvm_decl_rows.len().hash(&mut h);
        for row in &self.jvm_decl_rows {
            deps::fingerprint_debug(row, &mut h);
        }
        let mut known_pkgs: Vec<&String> = self.jvm_known_packages.iter().collect();
        known_pkgs.sort();
        known_pkgs.len().hash(&mut h);
        for pkg in known_pkgs {
            pkg.fingerprint(&mut h);
        }
        let mut heritage_keys: Vec<usize> = self.jvm_heritage.keys().copied().collect();
        heritage_keys.sort_unstable();
        heritage_keys.len().hash(&mut h);
        for k in heritage_keys {
            k.hash(&mut h);
            if let Some(v) = self.jvm_heritage.get(&k) {
                v.fingerprint(&mut h);
            }
        }
        let mut import_files: Vec<&Arc<str>> = self.jvm_imports.keys().collect();
        import_files.sort();
        import_files.len().hash(&mut h);
        for f in import_files {
            f.fingerprint(&mut h);
            if let Some(v) = self.jvm_imports.get(f) {
                deps::fingerprint_debug(v, &mut h);
            }
        }
        let mut local_files: Vec<&Arc<str>> = self.jvm_local_decls.keys().collect();
        local_files.sort();
        local_files.len().hash(&mut h);
        for f in local_files {
            f.fingerprint(&mut h);
            if let Some(v) = self.jvm_local_decls.get(f) {
                deps::fingerprint_debug(v, &mut h);
            }
        }
        let mut qual_files: Vec<&Arc<str>> = self.jvm_qualified_types.keys().collect();
        qual_files.sort();
        qual_files.len().hash(&mut h);
        for f in qual_files {
            f.fingerprint(&mut h);
            if let Some(v) = self.jvm_qualified_types.get(f) {
                deps::fingerprint_debug(v, &mut h);
            }
        }
        let mut tp_files: Vec<&Arc<str>> = self.jvm_type_params.keys().collect();
        tp_files.sort();
        tp_files.len().hash(&mut h);
        for f in tp_files {
            f.fingerprint(&mut h);
            if let Some(v) = self.jvm_type_params.get(f) {
                deps::fingerprint_debug(v, &mut h);
            }
        }
        let mut ctor_files: Vec<&Arc<str>> = self.jvm_ctor_type_spans.keys().collect();
        ctor_files.sort();
        ctor_files.len().hash(&mut h);
        for f in ctor_files {
            f.fingerprint(&mut h);
            if let Some(v) = self.jvm_ctor_type_spans.get(f) {
                deps::fingerprint_debug(v, &mut h);
            }
        }
        let mut pre_q: Vec<&Arc<str>> = self.jvm_pre_qualifier_files.iter().collect();
        pre_q.sort();
        pre_q.len().hash(&mut h);
        for f in pre_q {
            f.fingerprint(&mut h);
        }
        let mut pre_adj: Vec<&Arc<str>> = self.jvm_pre_qualifier_adjacent.keys().collect();
        pre_adj.sort();
        pre_adj.len().hash(&mut h);
        for f in pre_adj {
            f.fingerprint(&mut h);
            if let Some(v) = self.jvm_pre_qualifier_adjacent.get(f) {
                v.fingerprint(&mut h);
            }
        }
        let mut java_facts: Vec<&Arc<str>> = self.jvm_files_with_java_facts.iter().collect();
        java_facts.sort();
        java_facts.len().hash(&mut h);
        for f in java_facts {
            f.fingerprint(&mut h);
        }
        let mut static_recv: Vec<&Arc<str>> = self.jvm_static_receiver_sites.keys().collect();
        static_recv.sort();
        static_recv.len().hash(&mut h);
        for f in static_recv {
            f.fingerprint(&mut h);
            if let Some(v) = self.jvm_static_receiver_sites.get(f) {
                v.fingerprint(&mut h);
            }
        }
        deps::put_fingerprint(
            out,
            deps::whole_bucket_id(TableId::JvmTables),
            h.finish_non_zero(),
        );
    }
}

/// Swift-only resolver tables, lazily allocated when Swift files are indexed.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct SwiftTables {
    pub(super) swift_module_by_file: TrackedMap<String, Vec<String>>,
    pub(super) swift_type_aliases: TrackedMap<String, Vec<devmap_extract::model::SwiftTypeAlias>>,
    pub(super) swift_unassigned_type_mentions: TrackedMap<(String, String, String), u32>,
    pub(super) swift_type_header_mentions: TrackedSet<(String, String)>,
    pub(super) swift_module_files: TrackedMap<String, BTreeSet<String>>,
    pub(super) swift_module_symbols: TrackedMap<(String, String), Vec<PackageDecl>>,
}

impl SwiftTables {
    pub(super) fn new() -> Self {
        Self {
            swift_module_by_file: TrackedMap::new(TableId::SwiftModuleByFile),
            swift_type_aliases: TrackedMap::new(TableId::SwiftTypeAliases),
            swift_unassigned_type_mentions: TrackedMap::new(TableId::SwiftUnassignedTypeMentions),
            swift_type_header_mentions: TrackedSet::new(TableId::SwiftTypeHeaderMentions),
            swift_module_files: TrackedMap::new(TableId::SwiftModuleFiles),
            swift_module_symbols: TrackedMap::new(TableId::SwiftModuleSymbols),
        }
    }

    pub(super) fn write_fingerprints(&self, out: &mut deps::BucketMap) {
        self.swift_module_by_file.write_fingerprints(out);
        self.swift_type_aliases.write_fingerprints(out);
        self.swift_unassigned_type_mentions.write_fingerprints(out);
        self.swift_type_header_mentions.write_fingerprints(out);
        self.swift_module_files.write_fingerprints(out);
        self.swift_module_symbols.write_fingerprints(out);
    }
}

/// Svelte-only resolver tables, lazily allocated when Svelte files or Svelte
/// store definitions are indexed.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct SvelteTables {
    pub(super) svelte_store_bindings: TrackedMap<(String, Option<String>, String), Option<String>>,
    pub(super) svelte_store_types: TrackedMap<(String, String), Option<String>>,
    pub(super) svelte_store_types_by_name: TrackedMap<String, Option<String>>,
    pub(super) svelte_store_factories: TrackedMap<(String, String), Option<String>>,
}

impl SvelteTables {
    pub(super) fn new() -> Self {
        Self {
            svelte_store_bindings: TrackedMap::new(TableId::SvelteStoreBindings),
            svelte_store_types: TrackedMap::new(TableId::SvelteStoreTypes),
            svelte_store_types_by_name: TrackedMap::new(TableId::SvelteStoreTypesByName),
            svelte_store_factories: TrackedMap::new(TableId::SvelteStoreFactories),
        }
    }

    pub(super) fn write_fingerprints(&self, out: &mut deps::BucketMap) {
        self.svelte_store_bindings.write_fingerprints(out);
        self.svelte_store_types.write_fingerprints(out);
        self.svelte_store_types_by_name.write_fingerprints(out);
        self.svelte_store_factories.write_fingerprints(out);
    }
}

/// C++-only resolver tables, lazily allocated when C/C++/CUDA files are indexed.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct CppTables {
    pub(super) cpp_template_fn_facts:
        TrackedMap<(String, String), devmap_extract::model::CppTemplateFnFact>,
    pub(super) cpp_binding_type_args:
        TrackedMap<(String, String, String), Option<devmap_extract::model::CppCallTypeArg>>,
    pub(super) cpp_index: cpp_using::CppIndex,
}

impl CppTables {
    pub(super) fn new() -> Self {
        Self {
            cpp_template_fn_facts: TrackedMap::new(TableId::CppTemplateFnFacts),
            cpp_binding_type_args: TrackedMap::new(TableId::CppBindingTypeArgs),
            cpp_index: cpp_using::CppIndex::default(),
        }
    }

    pub(super) fn write_fingerprints(&self, out: &mut deps::BucketMap) {
        self.cpp_template_fn_facts.write_fingerprints(out);
        self.cpp_binding_type_args.write_fingerprints(out);
        self.cpp_index.write_fingerprints(out);
    }

    pub(super) fn write_empty_fingerprints(out: &mut deps::BucketMap) {
        cpp_using::CppIndex::default().write_fingerprints(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::deps::{
        opt_map_contains_key, opt_map_get, opt_set_contains, opt_value_get, DepRecordGuard, TableId,
    };

    fn with_recorded_deps<T>(f: impl FnOnce() -> T) -> (T, Vec<u64>) {
        let guard = DepRecordGuard::push();
        let out = f();
        (out, guard.finish_sorted())
    }

    #[test]
    fn none_language_table_dependency_tracking_matches_allocated_empty_box() {
        let none_box: Option<&RustTables> = None;
        let allocated = RustTables::new();
        let some_box: Option<&RustTables> = Some(&allocated);

        let key = "src/lib.rs";
        let (none_get, none_get_deps) = with_recorded_deps(|| {
            opt_map_get(
                none_box,
                TableId::RustCrateOfFile,
                |r| &r.rust_crate_of_file,
                key,
            )
            .is_some()
        });
        let (some_get, some_get_deps) = with_recorded_deps(|| {
            opt_map_get(
                some_box,
                TableId::RustCrateOfFile,
                |r| &r.rust_crate_of_file,
                key,
            )
            .is_some()
        });
        assert_eq!(none_get, some_get);
        assert_eq!(none_get_deps, some_get_deps);
        assert!(!none_get_deps.is_empty());

        let (none_contains, none_contains_deps) = with_recorded_deps(|| {
            opt_map_contains_key(
                none_box,
                TableId::RustCrateOfFile,
                |r| &r.rust_crate_of_file,
                key,
            )
        });
        let (some_contains, some_contains_deps) = with_recorded_deps(|| {
            opt_map_contains_key(
                some_box,
                TableId::RustCrateOfFile,
                |r| &r.rust_crate_of_file,
                key,
            )
        });
        assert_eq!(none_contains, some_contains);
        assert_eq!(none_contains_deps, some_contains_deps);

        let (none_set, none_set_deps) = with_recorded_deps(|| {
            opt_set_contains(
                none_box,
                TableId::RustGlobCollisions,
                |r| &r.rust_glob_collisions,
                key,
            )
        });
        let (some_set, some_set_deps) = with_recorded_deps(|| {
            opt_set_contains(
                some_box,
                TableId::RustGlobCollisions,
                |r| &r.rust_glob_collisions,
                key,
            )
        });
        assert_eq!(none_set, some_set);
        assert_eq!(none_set_deps, some_set_deps);
        assert!(!none_set_deps.is_empty());

        let (none_val, none_val_deps) = with_recorded_deps(|| {
            opt_value_get(none_box, TableId::RustSliceImplTypes, |r| {
                &r.rust_slice_impl_types
            })
            .is_some()
        });
        let (some_val, some_val_deps) = with_recorded_deps(|| {
            opt_value_get(some_box, TableId::RustSliceImplTypes, |r| {
                &r.rust_slice_impl_types
            })
            .is_some()
        });
        assert!(!none_val);
        assert!(some_val);
        assert_eq!(none_val_deps, some_val_deps);
        assert!(!none_val_deps.is_empty());
    }
}

#[cfg(all(test, feature = "parse"))]
mod parse_tests {
    use super::*;
    use crate::resolver::resolve_all::InMemoryChunkSink;
    use crate::resolver::seams::SeamIndexState;
    use crate::{ResolutionLimits, Resolver};
    use devmap_extract::{extract_file, ProjectManifests};

    fn assert_resolution_eq(
        left: &crate::model::ResolutionResult,
        right: &crate::model::ResolutionResult,
    ) {
        assert_eq!(
            serde_json::to_string(&left.edges).unwrap(),
            serde_json::to_string(&right.edges).unwrap()
        );
        assert_eq!(
            serde_json::to_string(&left.unresolved).unwrap(),
            serde_json::to_string(&right.unresolved).unwrap()
        );
    }

    #[test]
    fn single_language_corpus_leaves_absent_language_tables_none() {
        let ts_files = vec![
            extract_file("src/a.ts", "export function helper(): number { return 1; }"),
            extract_file(
                "src/b.ts",
                "import { helper } from './a';\nexport function run() { return helper(); }",
            ),
        ];
        let mut resolver = Resolver::new();
        resolver.index_extractions(&ts_files);
        for group in LangTableGroup::ALL {
            assert!(
                !resolver.has_language_tables(group),
                "TS-only corpus must not allocate {group:?} tables"
            );
        }

        let py_files = vec![
            extract_file("pkg/a.py", "def helper():\n    return 1\n"),
            extract_file(
                "pkg/b.py",
                "from pkg.a import helper\ndef run():\n    return helper()\n",
            ),
        ];
        resolver.index_extractions(&py_files);
        assert!(resolver.has_language_tables(LangTableGroup::Python));
        for group in LangTableGroup::ALL {
            if group != LangTableGroup::Python {
                assert!(
                    !resolver.has_language_tables(group),
                    "Python-only corpus must not allocate {group:?} tables"
                );
            }
        }
    }

    #[test]
    fn snapshot_v08_round_trips_sparse_language_tables_and_rejects_v07() {
        let manifests = ProjectManifests::default();
        let corpus = vec![
            extract_file("src/lib.rs", "pub fn greet() -> i32 { 42 }\n"),
            extract_file("src/main.rs", "fn main() { crate::greet(); }\n"),
        ];
        let mut resolver = Resolver::new();
        resolver.index_project_manifests(&manifests);
        resolver.index_extractions(&corpus);
        assert!(resolver.has_language_tables(LangTableGroup::Rust));
        assert!(!resolver.has_language_tables(LangTableGroup::Python));
        assert!(!resolver.has_language_tables(LangTableGroup::Go));

        let mut bytes = resolver.to_snapshot_bytes().expect("encode v08 snapshot");
        assert_eq!(&bytes[..8], b"DMRSLV08");

        let restored =
            Resolver::from_snapshot_bytes(&bytes, &manifests).expect("decode v08 snapshot");
        assert!(restored.has_language_tables(LangTableGroup::Rust));
        for group in LangTableGroup::ALL {
            if group != LangTableGroup::Rust {
                assert!(
                    !restored.has_language_tables(group),
                    "restored snapshot must keep absent {group:?} as None"
                );
            }
        }
        let orig_res = resolver.resolve_all(&corpus).expect("orig resolve");
        let restored_res = restored.resolve_all(&corpus).expect("restored resolve");
        assert_resolution_eq(&orig_res, &restored_res);

        bytes[..8].copy_from_slice(b"DMRSLV07");
        assert!(
            Resolver::from_snapshot_bytes(&bytes, &manifests).is_err(),
            "DMRSLV07 snapshot must be rejected"
        );
    }

    #[test]
    fn early_language_table_dropping_preserves_exact_resolution_parity() {
        // Chunk 0: Python files; Chunk 1: Rust files; Chunk 2: Go files.
        let corpus = vec![
            extract_file("py/a.py", "def py_leaf():\n    return 1\n"),
            extract_file(
                "py/b.py",
                "from py.a import py_leaf\ndef py_main():\n    return py_leaf()\n",
            ),
            extract_file("rs/lib.rs", "pub fn rs_leaf() -> i32 { 1 }\n"),
            extract_file("rs/main.rs", "fn main() { crate::rs_leaf(); }\n"),
            extract_file("go/a.go", "package demo\nfunc GoLeaf() int { return 1 }\n"),
            extract_file(
                "go/b.go",
                "package demo\nfunc GoMain() int { return GoLeaf() }\n",
            ),
        ];
        let chunk_size = 2;
        let seam_state = SeamIndexState::from_extractions(&corpus);
        let mut last_chunk_by_lang = [None; LangTableGroup::COUNT];
        for (idx, ext) in corpus.iter().enumerate() {
            if let Some(group) = LangTableGroup::for_extraction(ext) {
                last_chunk_by_lang[group.index()] = Some(idx / chunk_size);
            }
        }
        assert_eq!(last_chunk_by_lang[LangTableGroup::Python.index()], Some(0));
        assert_eq!(last_chunk_by_lang[LangTableGroup::Rust.index()], Some(1));
        assert_eq!(last_chunk_by_lang[LangTableGroup::Go.index()], Some(2));

        let mut baseline = Resolver::new();
        baseline.index_extractions(&corpus);
        let mut baseline_sink = InMemoryChunkSink::new();
        let baseline_summary = baseline
            .resolve_all_streaming_from_chunks_with_limits_reusing(
                corpus.len(),
                &seam_state,
                ResolutionLimits::default(),
                &BTreeMap::new(),
                chunk_size,
                |start, count| Ok(corpus[start..start + count].to_vec()),
                &mut baseline_sink,
            )
            .expect("baseline streaming resolve");
        let baseline_result =
            baseline_summary.finalize(baseline_sink.edges, baseline_sink.unresolved);

        let mut dropping = Resolver::new();
        dropping.index_extractions(&corpus);
        let mut dropping_sink = InMemoryChunkSink::new();
        let mut drop_events = 0usize;
        let dropping_summary = dropping
            .resolve_all_streaming_from_chunks_with_limits_reusing_dropping(
                corpus.len(),
                &seam_state,
                ResolutionLimits::default(),
                &BTreeMap::new(),
                chunk_size,
                |start, count| Ok(corpus[start..start + count].to_vec()),
                &mut dropping_sink,
                Some(last_chunk_by_lang),
                || {
                    drop_events += 1;
                },
            )
            .expect("dropping streaming resolve");
        let dropping_result =
            dropping_summary.finalize(dropping_sink.edges, dropping_sink.unresolved);

        assert_eq!(drop_events, 3, "Python, Rust, and Go should each drop once");
        assert!(!dropping.has_language_tables(LangTableGroup::Python));
        assert!(!dropping.has_language_tables(LangTableGroup::Rust));
        assert!(!dropping.has_language_tables(LangTableGroup::Go));
        assert_resolution_eq(&baseline_result, &dropping_result);
    }

    #[test]
    fn delta_update_with_boxed_and_interned_tables_matches_cold_index() {
        let manifests = ProjectManifests::default();
        let prior_py = extract_file(
            "pkg/caller.py",
            "from pkg.leaf import leaf\ndef main():\n    return leaf()\n",
        );
        let leaf_py = extract_file("pkg/leaf.py", "def leaf():\n    return 1\n");
        let ts_file = extract_file("src/a.ts", "export function helper() { return 1; }\n");
        let initial = vec![leaf_py.clone(), prior_py.clone(), ts_file.clone()];

        let mut delta_resolver = Resolver::new();
        delta_resolver.index_project_manifests(&manifests);
        delta_resolver.index_extractions(&initial);
        assert!(delta_resolver.has_language_tables(LangTableGroup::Python));
        assert!(!delta_resolver.has_language_tables(LangTableGroup::Rust));
        assert!(!delta_resolver.has_language_tables(LangTableGroup::Go));

        // Body edit on `pkg/caller.py` exercises delta removal + re-index of
        // boxed `PythonTables` and interned shared tables while absent boxes stay `None`.
        let edited_py = extract_file(
            "pkg/caller.py",
            "from pkg.leaf import leaf\ndef main():\n    x = leaf()\n    return x\n",
        );
        let outcome = delta_resolver.update_extractions_delta(
            std::slice::from_ref(&edited_py),
            std::slice::from_ref(&prior_py),
            &[],
        );
        assert!(
            matches!(outcome, crate::resolver::DeltaIndexOutcome::Applied { .. }),
            "expected Applied delta outcome, got {outcome:?}"
        );
        assert!(delta_resolver.has_language_tables(LangTableGroup::Python));
        for group in LangTableGroup::ALL {
            if group != LangTableGroup::Python {
                assert!(
                    !delta_resolver.has_language_tables(group),
                    "absent {group:?} box must remain None after delta update"
                );
            }
        }

        let updated = vec![leaf_py, edited_py, ts_file];
        let mut cold_resolver = Resolver::new();
        cold_resolver.index_project_manifests(&manifests);
        cold_resolver.index_extractions(&updated);

        let delta_res = delta_resolver.resolve_all(&updated).expect("delta resolve");
        let cold_res = cold_resolver.resolve_all(&updated).expect("cold resolve");
        assert_resolution_eq(&delta_res, &cold_res);
    }
}
