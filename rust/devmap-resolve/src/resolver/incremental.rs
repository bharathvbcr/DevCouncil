use std::collections::{BTreeMap, BTreeSet};

use super::*;

/// Summary of an incremental [`Resolver::patch_extractions`] call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PatchReport {
    /// Files whose Pass 2 index tables were recomputed (changed files plus any
    /// cross-file Pass 2 dependents). Callers reusing per-file resolution
    /// results should re-resolve at least these files alongside their affected
    /// closure.
    pub pass2_reindexed: BTreeSet<String>,
    /// True when the patch changed a cross-file surface that requires
    /// resolving every file rather than narrowing to an affected closure.
    pub full_resolve_required: bool,
}

/// Per-file reverse-index metadata recorded during Pass 1 and Pass 2 so
/// [`Resolver::unindex_file`] removes a file's entries in O(|file|) without
/// scanning global tables.
#[derive(Debug, Clone)]
pub(super) struct FileIndexJournal {
    pub(super) language: String,
    pub(super) family: LangFamily,
    // Pass 1 inverted-table keys
    pub(super) symbol_index_keys: BTreeSet<String>,
    pub(super) type_methods_keys: BTreeSet<(LangFamily, String, String)>,
    pub(super) type_fields_keys: BTreeSet<(LangFamily, String, String)>,
    pub(super) selector_keys: BTreeSet<String>,
    pub(super) entry_name_keys: BTreeSet<String>,
    pub(super) rust_blanket_keys: BTreeSet<String>,
    pub(super) rust_deref_owners: BTreeSet<String>,
    pub(super) go_package: Option<(String, String)>,
    pub(super) go_pkg_sym_keys: BTreeSet<(String, String, String)>,
    pub(super) go_pkg_method_keys: BTreeSet<(String, String, String)>,
    pub(super) go_member_vetoes: BTreeSet<(String, String, String)>,
    pub(super) go_unvouched_dir: Option<String>,
    pub(super) decl_loss_go_dir: Option<String>,
    pub(super) swift_modules: Vec<String>,
    pub(super) swift_module_sym_keys: BTreeSet<(String, String)>,
    pub(super) swift_type_alias_keys: BTreeSet<String>,
    pub(super) swift_type_header_mentions: BTreeSet<(String, String)>,
    pub(super) jvm_pkg_sym_keys: BTreeSet<(String, String)>,
    pub(super) pass1_uppercase_locals: BTreeSet<String>,
    pub(super) has_exports: bool,
    pub(super) declared_type_names: BTreeSet<String>,
    pub(super) declared_symbol_names: BTreeSet<String>,
    // Pass 2 inverted-table keys
    pub(super) supertype_edges: BTreeSet<(LangFamily, String, String)>,
    pub(super) ruby_mixin_edges: BTreeSet<(String, String)>,
    pub(super) rust_aliased_names: BTreeSet<String>,
    pub(super) inert_values: BTreeSet<String>,
    pub(super) pass2_uppercase_locals: BTreeSet<String>,
}

impl Default for FileIndexJournal {
    fn default() -> Self {
        Self {
            language: String::new(),
            family: LangFamily::Generic,
            symbol_index_keys: BTreeSet::new(),
            type_methods_keys: BTreeSet::new(),
            type_fields_keys: BTreeSet::new(),
            selector_keys: BTreeSet::new(),
            entry_name_keys: BTreeSet::new(),
            rust_blanket_keys: BTreeSet::new(),
            rust_deref_owners: BTreeSet::new(),
            go_package: None,
            go_pkg_sym_keys: BTreeSet::new(),
            go_pkg_method_keys: BTreeSet::new(),
            go_member_vetoes: BTreeSet::new(),
            go_unvouched_dir: None,
            decl_loss_go_dir: None,
            swift_modules: Vec::new(),
            swift_module_sym_keys: BTreeSet::new(),
            swift_type_alias_keys: BTreeSet::new(),
            swift_type_header_mentions: BTreeSet::new(),
            jvm_pkg_sym_keys: BTreeSet::new(),
            pass1_uppercase_locals: BTreeSet::new(),
            has_exports: false,
            declared_type_names: BTreeSet::new(),
            declared_symbol_names: BTreeSet::new(),
            supertype_edges: BTreeSet::new(),
            ruby_mixin_edges: BTreeSet::new(),
            rust_aliased_names: BTreeSet::new(),
            inert_values: BTreeSet::new(),
            pass2_uppercase_locals: BTreeSet::new(),
        }
    }
}

/// Backing reference counts and per-file journals for incremental patching.
#[derive(Default)]
pub(super) struct IncrementalIndexState {
    pub(super) file_journals: BTreeMap<String, FileIndexJournal>,
    pub(super) basename_files: BTreeMap<String, BTreeSet<String>>,
    pub(super) path_depth_counts: BTreeMap<usize, usize>,
    pub(super) rust_deref_by_owner: BTreeMap<String, BTreeMap<String, String>>,
    pub(super) supertype_counts: BTreeMap<(LangFamily, String, String), usize>,
    pub(super) ruby_mixin_counts: BTreeMap<(String, String), usize>,
    pub(super) rust_aliased_name_counts: BTreeMap<String, usize>,
    pub(super) swift_type_aliases_by_name:
        BTreeMap<String, BTreeMap<String, Vec<devmap_extract::model::SwiftTypeAlias>>>,
    pub(super) swift_type_header_counts: BTreeMap<(String, String), usize>,
    pub(super) go_member_veto_counts: BTreeMap<(String, String, String), usize>,
    pub(super) go_unvouched_dir_counts: BTreeMap<String, usize>,
    pub(super) external_incomplete_go_dirs: BTreeSet<String>,
    pub(super) decl_loss_go_dir_counts: BTreeMap<String, usize>,
    /// Kotlin `typealias` (`Struct`) entries shadowed by a real Kotlin
    /// declaration of the same bare name. Restored if the shadowing declaration
    /// is removed.
    pub(super) kotlin_shadowed_aliases: BTreeMap<String, Vec<IndexedSymbol>>,
}

impl IncrementalIndexState {
    pub(super) fn clear(&mut self) {
        self.file_journals.clear();
        self.basename_files.clear();
        self.path_depth_counts.clear();
        self.rust_deref_by_owner.clear();
        self.supertype_counts.clear();
        self.ruby_mixin_counts.clear();
        self.rust_aliased_name_counts.clear();
        self.swift_type_aliases_by_name.clear();
        self.swift_type_header_counts.clear();
        self.go_member_veto_counts.clear();
        self.go_unvouched_dir_counts.clear();
        self.external_incomplete_go_dirs.clear();
        self.decl_loss_go_dir_counts.clear();
        self.kotlin_shadowed_aliases.clear();
    }
}

/// Read-only corpus-level directory/package sets used during Pass 2.
pub(super) struct Pass2CorpusCtx {
    pub(super) python_packages: BTreeSet<String>,
    pub(super) rust_crates: BTreeSet<String>,
    pub(super) js_dir_names: BTreeSet<String>,
    pub(super) jvm_package_dirs: BTreeSet<String>,
}

/// Remove every entry whose first tuple element equals `file` from a `TrackedMap<(String, K2), V>`.
fn remove_file_pair_map<K2: Ord + Clone, V>(map: &mut TrackedMap<(String, K2), V>, file: &str) {
    let inner = map.as_mut_untracked();
    let keys: Vec<(String, K2)> = inner.keys().filter(|(f, _)| f == file).cloned().collect();
    for key in keys {
        inner.remove(&key);
    }
}

/// Remove every entry whose first tuple element equals `file` from a `TrackedSet<(String, K2)>`.
fn remove_file_pair_set<K2: Ord + Clone>(set: &mut TrackedSet<(String, K2)>, file: &str) {
    let inner = set.as_mut_untracked();
    let keys: Vec<(String, K2)> = inner.iter().filter(|(f, _)| f == file).cloned().collect();
    for key in keys {
        inner.remove(&key);
    }
}

/// Remove every entry whose first tuple element equals `file` from a `TrackedMap<(String, K2, K3), V>`.
fn remove_file_triple_map<K2: Ord + Clone, K3: Ord + Clone, V>(
    map: &mut TrackedMap<(String, K2, K3), V>,
    file: &str,
) {
    let inner = map.as_mut_untracked();
    let keys: Vec<(String, K2, K3)> = inner
        .keys()
        .filter(|(f, _, _)| f == file)
        .cloned()
        .collect();
    for key in keys {
        inner.remove(&key);
    }
}

/// Remove every entry whose first tuple element equals `file` from a `TrackedSet<(String, K2, K3)>`.
fn remove_file_triple_set<K2: Ord + Clone, K3: Ord + Clone>(
    set: &mut TrackedSet<(String, K2, K3)>,
    file: &str,
) {
    let inner = set.as_mut_untracked();
    let keys: Vec<(String, K2, K3)> = inner
        .iter()
        .filter(|(f, _, _)| f == file)
        .cloned()
        .collect();
    for key in keys {
        inner.remove(&key);
    }
}

/// Remove every key starting with `prefix` (where `prefix` ends with `':'`) in O(log N + k).
fn remove_colon_prefix_map<V>(map: &mut TrackedMap<String, V>, prefix_without_colon: &str) {
    let inner = map.as_mut_untracked();
    let start = format!("{prefix_without_colon}:");
    let end = format!("{prefix_without_colon};");
    let keys: Vec<String> = inner.range(start..end).map(|(k, _)| k.clone()).collect();
    for key in keys {
        inner.remove(&key);
    }
}

/// Remove every key starting with `prefix` (where `prefix` ends with `':'`) in O(log N + k).
fn remove_colon_prefix_set(set: &mut TrackedSet<String>, prefix_without_colon: &str) {
    let inner = set.as_mut_untracked();
    let start = format!("{prefix_without_colon}:");
    let end = format!("{prefix_without_colon};");
    let keys: Vec<String> = inner.range(start..end).cloned().collect();
    for key in keys {
        inner.remove(&key);
    }
}

fn dec_refcount<K: Ord + Clone>(counts: &mut BTreeMap<K, usize>, set: &mut TrackedSet<K>, key: &K) {
    if let Some(count) = counts.get_mut(key) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            counts.remove(key);
            set.remove(key);
        }
    }
}

pub(super) fn inc_refcount<K: Ord + Clone>(
    counts: &mut BTreeMap<K, usize>,
    set: &mut TrackedSet<K>,
    key: K,
) {
    let count = counts.entry(key.clone()).or_insert(0);
    *count += 1;
    if *count == 1 {
        set.insert(key);
    }
}

impl Resolver {
    pub(super) fn clear_name_memo(&self) {
        if let Ok(mut memo) = self.name_memo.lock() {
            memo.clear();
        }
    }

    pub(super) fn register_file_path_universe(&mut self, file_path: &str) {
        // Depth tracking for `max_indexed_path_depth`.
        let depth = file_path.split('/').count();
        *self.incremental.path_depth_counts.entry(depth).or_insert(0) += 1;
        if depth > *self.max_indexed_path_depth.get() {
            self.max_indexed_path_depth.set(depth);
        }
        // Basename tracking for `unique_basename`.
        let basename = file_path
            .rsplit('/')
            .next()
            .unwrap_or(file_path)
            .to_string();
        let files = self
            .incremental
            .basename_files
            .entry(basename.clone())
            .or_default();
        files.insert(file_path.to_string());
        let unique = if files.len() == 1 {
            Some(file_path.to_string())
        } else {
            None
        };
        self.unique_basename.insert(basename, unique);
        // `files_by_dir`
        let dir = Self::parent_dir(file_path);
        let group = self.files_by_dir.entry(dir).or_default();
        if let Err(pos) = group.binary_search_by(|p| p.as_str().cmp(file_path)) {
            group.insert(pos, file_path.to_string());
        }
        // `py_files_by_name`
        if file_path.ends_with(".py") {
            let name = file_path
                .rsplit('/')
                .next()
                .unwrap_or(file_path)
                .to_string();
            let group = self.py_files_by_name.entry(name).or_default();
            if let Err(pos) = group.binary_search_by(|p| p.as_str().cmp(file_path)) {
                group.insert(pos, file_path.to_string());
            }
        }
    }

    fn unregister_file_path_universe(&mut self, file_path: &str) {
        let depth = file_path.split('/').count();
        if let Some(count) = self.incremental.path_depth_counts.get_mut(&depth) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.incremental.path_depth_counts.remove(&depth);
            }
        }
        self.max_indexed_path_depth.set(
            self.incremental
                .path_depth_counts
                .keys()
                .next_back()
                .copied()
                .unwrap_or(0),
        );

        let basename = file_path
            .rsplit('/')
            .next()
            .unwrap_or(file_path)
            .to_string();
        if let Some(files) = self.incremental.basename_files.get_mut(&basename) {
            files.remove(file_path);
            match files.len() {
                0 => {
                    self.incremental.basename_files.remove(&basename);
                    self.unique_basename.remove(&basename);
                }
                1 => {
                    let only = files.iter().next().cloned();
                    self.unique_basename.insert(basename, only);
                }
                _ => {
                    self.unique_basename.insert(basename, None);
                }
            }
        }

        let dir = Self::parent_dir(file_path);
        if let Some(group) = self.files_by_dir.get_mut(&dir) {
            if let Ok(pos) = group.binary_search_by(|p| p.as_str().cmp(file_path)) {
                group.remove(pos);
            }
            if group.is_empty() {
                self.files_by_dir.remove(&dir);
            }
        }

        if file_path.ends_with(".py") {
            let name = file_path.rsplit('/').next().unwrap_or(file_path);
            if let Some(group) = self.py_files_by_name.get_mut(name) {
                if let Ok(pos) = group.binary_search_by(|p| p.as_str().cmp(file_path)) {
                    group.remove(pos);
                }
                if group.is_empty() {
                    self.py_files_by_name.remove(name);
                }
            }
        }
    }

    /// Unindex only Pass 2 tables for `file_path`, leaving Pass 1 tables intact.
    pub(super) fn unindex_file_pass2(&mut self, file_path: &str) {
        self.path_module_bindings.remove(file_path);
        self.py_search_dirs.remove(file_path);
        self.import_bindings.remove(file_path);
        self.cstyle_included_files.remove(file_path);
        self.js_objects.remove(file_path);
        self.external_imports.remove(file_path);
        self.unindexed_local_imports.remove(file_path);
        self.external_module_roots.remove(file_path);
        self.local_module_roots.remove(file_path);
        self.python_import_binds.remove(file_path);
        self.python_dynamic_all.remove(file_path);
        self.py_facts_extracted.remove(file_path);

        remove_file_pair_map(&mut self.python_bases, file_path);
        remove_file_pair_set(&mut self.python_decorated, file_path);
        remove_file_pair_map(&mut self.python_class_enclosers, file_path);
        remove_file_pair_map(&mut self.python_scoped_import_bindings, file_path);
        remove_file_pair_set(&mut self.python_ambiguous_scoped_imports, file_path);
        remove_file_triple_set(&mut self.py_local_rebindings, file_path);
        remove_file_triple_set(&mut self.py_multi_bound_locals, file_path);
        remove_file_triple_set(&mut self.py_callable_params, file_path);
        remove_file_triple_map(&mut self.py_attr_assigns, file_path);
        remove_file_triple_map(&mut self.py_tuple_unpacks, file_path);
        remove_file_pair_map(&mut self.py_return_shapes, file_path);
        remove_file_pair_map(&mut self.py_fixtures, file_path);
        remove_file_pair_set(&mut self.py_fixture_functions, file_path);
        remove_file_pair_map(&mut self.py_parametrized_params, file_path);
        remove_file_pair_map(&mut self.value_imports, file_path);
        remove_file_pair_map(&mut self.module_value_types, file_path);
        remove_file_pair_map(&mut self.module_value_members, file_path);
        remove_file_pair_map(&mut self.module_value_factories, file_path);
        remove_file_triple_map(&mut self.rust_import_targets, file_path);
        remove_file_triple_map(&mut self.kotlin_binding_type_args, file_path);

        remove_colon_prefix_map(&mut self.receiver_types, file_path);
        remove_colon_prefix_map(&mut self.scoped_receiver_types, file_path);
        remove_colon_prefix_map(&mut self.declared_types, file_path);
        remove_colon_prefix_map(&mut self.field_initializers, file_path);
        remove_colon_prefix_set(&mut self.poisoned_receiver_keys, file_path);
        remove_colon_prefix_set(
            &mut self.poisoned_receiver_keys,
            &format!("field-initializer:{file_path}"),
        );
        remove_colon_prefix_set(
            &mut self.poisoned_receiver_keys,
            &format!("field-initializer-unowned:{file_path}"),
        );

        if let Some(journal) = self.incremental.file_journals.get_mut(file_path) {
            for edge in std::mem::take(&mut journal.supertype_edges) {
                if let Some(count) = self.incremental.supertype_counts.get_mut(&edge) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        self.incremental.supertype_counts.remove(&edge);
                        let (family, subtype, supertype) = edge;
                        if let Some(set) = self.supertypes.get_mut(&(family, subtype.clone())) {
                            set.remove(&supertype);
                            if set.is_empty() {
                                self.supertypes.remove(&(family, subtype.clone()));
                            }
                        }
                        if let Some(set) = self.subtypes.get_mut(&(family, supertype.clone())) {
                            set.remove(&subtype);
                            if set.is_empty() {
                                self.subtypes.remove(&(family, supertype));
                            }
                        }
                    }
                }
            }
            for edge in std::mem::take(&mut journal.ruby_mixin_edges) {
                if let Some(count) = self.incremental.ruby_mixin_counts.get_mut(&edge) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        self.incremental.ruby_mixin_counts.remove(&edge);
                        let (supertype, subtype) = edge;
                        if let Some(set) = self.ruby_mixin_includers.get_mut(&supertype) {
                            set.remove(&subtype);
                            if set.is_empty() {
                                self.ruby_mixin_includers.remove(&supertype);
                            }
                        }
                    }
                }
            }
            for aliased in std::mem::take(&mut journal.rust_aliased_names) {
                dec_refcount(
                    &mut self.incremental.rust_aliased_name_counts,
                    &mut self.rust_aliased_names,
                    &aliased,
                );
            }
            for inert in std::mem::take(&mut journal.inert_values) {
                self.inert_values.remove(&inert);
            }
            let pass1_upper = &journal.pass1_uppercase_locals;
            for local in std::mem::take(&mut journal.pass2_uppercase_locals) {
                if !pass1_upper.contains(&local) {
                    self.uppercase_local_names
                        .remove(&(file_path.to_string(), local));
                }
            }
        }
    }

    /// Remove a single file's entries from all per-file and inverted index
    /// tables. Returns `true` if the file was previously indexed.
    pub fn unindex_file(&mut self, file_path: &str) -> bool {
        self.clear_name_memo();
        if !self.incremental.file_journals.contains_key(file_path) {
            return false;
        }
        self.unindex_file_pass2(file_path);

        let Some(journal) = self.incremental.file_journals.remove(file_path) else {
            return false;
        };

        self.unregister_file_path_universe(file_path);

        // Strictly per-file Pass 1 tables
        self.file_symbols.remove(file_path);
        self.rust_crate_of_file.remove(file_path);
        self.default_exports.remove(file_path);
        self.star_export_files.remove(file_path);
        self.go_package_by_file.remove(file_path);
        self.go_constrained_files.remove(file_path);
        self.swift_module_by_file.remove(file_path);
        self.jvm_package_by_file.remove(file_path);
        self.rust_inline_modules.remove(file_path);
        self.rust_site_scope.remove(file_path);
        self.rust_interim_files.remove(file_path);
        self.rust_impl_row_files.remove(file_path);
        self.declaration_loss_scopes.remove(file_path);

        remove_file_pair_map(&mut self.rust_signatures, file_path);
        remove_file_pair_set(&mut self.unexported_symbols, file_path);
        remove_file_pair_map(&mut self.return_types, file_path);
        remove_file_pair_map(&mut self.qualified_names, file_path);
        remove_file_pair_set(&mut self.shared_identities, file_path);
        remove_file_pair_map(&mut self.symbol_parents, file_path);
        remove_file_triple_map(&mut self.scope_children, file_path);
        remove_file_triple_set(&mut self.scope_locals, file_path);
        remove_file_pair_set(&mut self.uppercase_local_names, file_path);
        remove_file_pair_set(&mut self.rust_cfg_bodies, file_path);
        remove_file_triple_map(&mut self.rust_method_impls, file_path);
        remove_file_triple_map(&mut self.swift_unassigned_type_mentions, file_path);
        remove_file_pair_map(&mut self.kotlin_fn_facts, file_path);

        // Inverted Pass 1 tables
        for key in &journal.symbol_index_keys {
            if let Some(hits) = self.symbol_index.get_mut(key) {
                hits.retain(|(f, _, _, _)| f != file_path);
                if hits.is_empty() {
                    self.symbol_index.remove(key);
                }
            }
            if let Some(shadowed) = self.incremental.kotlin_shadowed_aliases.get_mut(key) {
                shadowed.retain(|(f, _, _, _)| f != file_path);
                if shadowed.is_empty() {
                    self.incremental.kotlin_shadowed_aliases.remove(key);
                }
            }
            if journal.family == LangFamily::Kotlin {
                self.reconcile_kotlin_aliases_for_key(key);
            }
        }
        for key in &journal.type_methods_keys {
            if let Some(hits) = self.type_methods.get_mut(key) {
                hits.retain(|(f, _)| f != file_path);
                if hits.is_empty() {
                    self.type_methods.remove(key);
                }
            }
        }
        for key in &journal.type_fields_keys {
            if let Some(hits) = self.type_fields.get_mut(key) {
                hits.retain(|(f, _)| f != file_path);
                if hits.is_empty() {
                    self.type_fields.remove(key);
                }
            }
        }
        for key in &journal.selector_keys {
            if let Some(hits) = self.selector_symbols.get_mut(key) {
                hits.retain(|decl| decl.file != file_path);
                if hits.is_empty() {
                    self.selector_symbols.remove(key);
                }
            }
        }
        for key in &journal.entry_name_keys {
            if let Some(hits) = self.entry_names.get_mut(key) {
                hits.retain(|f| f != file_path);
                if hits.is_empty() {
                    self.entry_names.remove(key);
                }
            }
        }
        for key in &journal.rust_blanket_keys {
            if let Some(hits) = self.rust_blanket_methods.get_mut(key) {
                hits.retain(|(f, _)| f != file_path);
                if hits.is_empty() {
                    self.rust_blanket_methods.remove(key);
                }
            }
        }
        for owner in &journal.rust_deref_owners {
            if let Some(by_file) = self.incremental.rust_deref_by_owner.get_mut(owner) {
                by_file.remove(file_path);
                if by_file.is_empty() {
                    self.incremental.rust_deref_by_owner.remove(owner);
                    self.rust_deref_targets.remove(owner);
                } else {
                    let mut targets = by_file.values();
                    let first = targets.next().expect("non-empty");
                    let unanimous = targets.all(|t| t == first);
                    self.rust_deref_targets
                        .insert(owner.clone(), unanimous.then(|| first.clone()));
                }
            }
        }
        if let Some((dir, pkg)) = &journal.go_package {
            self.go_model.unindex_file(file_path, dir, pkg);
        }
        for key in &journal.go_pkg_sym_keys {
            if let Some(hits) = self.go_package_symbols.get_mut(key) {
                hits.retain(|(f, _, _)| f != file_path);
                if hits.is_empty() {
                    self.go_package_symbols.remove(key);
                }
            }
        }
        for key in &journal.go_pkg_method_keys {
            if let Some(hits) = self.go_package_methods.get_mut(key) {
                hits.retain(|(f, _)| f != file_path);
                if hits.is_empty() {
                    self.go_package_methods.remove(key);
                }
            }
        }
        for key in &journal.go_member_vetoes {
            dec_refcount(
                &mut self.incremental.go_member_veto_counts,
                &mut self.go_package_member_vetoes,
                key,
            );
        }
        if let Some(dir) = &journal.go_unvouched_dir {
            if let Some(count) = self.incremental.go_unvouched_dir_counts.get_mut(dir) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.incremental.go_unvouched_dir_counts.remove(dir);
                    if !self.incremental.external_incomplete_go_dirs.contains(dir) {
                        self.go_package_dirs_unvouched.remove(dir);
                    }
                }
            }
        }
        if let Some(go_dir_key) = &journal.decl_loss_go_dir {
            dec_refcount(
                &mut self.incremental.decl_loss_go_dir_counts,
                &mut self.declaration_loss_scopes,
                go_dir_key,
            );
        }
        for module in &journal.swift_modules {
            if let Some(files) = self.swift_module_files.get_mut(module) {
                files.remove(file_path);
                if files.is_empty() {
                    self.swift_module_files.remove(module);
                }
            }
        }
        for key in &journal.swift_module_sym_keys {
            if let Some(hits) = self.swift_module_symbols.get_mut(key) {
                hits.retain(|(f, _, _)| f != file_path);
                if hits.is_empty() {
                    self.swift_module_symbols.remove(key);
                }
            }
        }
        for alias_name in &journal.swift_type_alias_keys {
            if let Some(by_file) = self
                .incremental
                .swift_type_aliases_by_name
                .get_mut(alias_name)
            {
                by_file.remove(file_path);
                if by_file.is_empty() {
                    self.incremental
                        .swift_type_aliases_by_name
                        .remove(alias_name);
                    self.swift_type_aliases.remove(alias_name);
                } else {
                    let rebuilt: Vec<_> = by_file.values().flatten().cloned().collect();
                    self.swift_type_aliases.insert(alias_name.clone(), rebuilt);
                }
            }
        }
        for mention in &journal.swift_type_header_mentions {
            dec_refcount(
                &mut self.incremental.swift_type_header_counts,
                &mut self.swift_type_header_mentions,
                mention,
            );
        }
        for key in &journal.jvm_pkg_sym_keys {
            if let Some(files) = self.jvm_package_symbols.get_mut(key) {
                files.remove(file_path);
                if files.is_empty() {
                    self.jvm_package_symbols.remove(key);
                }
            }
        }
        true
    }

    pub(super) fn reconcile_kotlin_aliases_for_key(&mut self, key: &str) {
        let mut all_hits = self.symbol_index.remove(key).unwrap_or_default();
        if let Some(shadowed) = self.incremental.kotlin_shadowed_aliases.remove(key) {
            all_hits.extend(shadowed);
        }
        if all_hits.is_empty() {
            return;
        }
        let has_kotlin_decl = all_hits.iter().any(|(_, kind, family, _)| {
            *family == LangFamily::Kotlin && Self::kotlin_declaration_an_alias_yields_to(*kind)
        });
        if has_kotlin_decl {
            let mut kept = Vec::with_capacity(all_hits.len());
            let mut shadowed = Vec::new();
            for entry in all_hits {
                if entry.2 == LangFamily::Kotlin && entry.1 == SymbolKind::Struct {
                    shadowed.push(entry);
                } else {
                    kept.push(entry);
                }
            }
            if !shadowed.is_empty() {
                shadowed.sort_by(|a, b| a.0.cmp(&b.0));
                self.incremental
                    .kotlin_shadowed_aliases
                    .insert(key.to_string(), shadowed);
            }
            if !kept.is_empty() {
                kept.sort_by(|a, b| a.0.cmp(&b.0));
                self.symbol_index.insert(key.to_string(), kept);
            }
        } else {
            all_hits.sort_by(|a, b| a.0.cmp(&b.0));
            self.symbol_index.insert(key.to_string(), all_hits);
        }
    }

    /// Incrementally patch the resolver index for `changed_paths` (present in
    /// `all_extractions`) and `deleted_paths` (absent from `all_extractions`).
    ///
    /// Produces the exact same internal table state as calling
    /// [`Self::index_extractions`] on `all_extractions` from scratch, while
    /// avoiding whole-corpus re-indexing on steady-state edits.
    pub fn patch_extractions(
        &mut self,
        all_extractions: &[Extraction],
        changed_paths: &BTreeSet<String>,
        deleted_paths: &BTreeSet<String>,
    ) -> PatchReport {
        self.clear_name_memo();
        if changed_paths.is_empty() && deleted_paths.is_empty() {
            return PatchReport::default();
        }

        // Snapshot pre-patch metadata for touched files so we know exactly
        // which cross-file tables and Pass 2 dependents need refreshing.
        let mut touched_families: BTreeSet<LangFamily> = BTreeSet::new();
        let mut touched_languages: BTreeSet<String> = BTreeSet::new();
        let mut file_set_changed = !deleted_paths.is_empty();
        let mut exports_touched = false;
        let mut old_default_exports: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut old_type_names: BTreeSet<String> = BTreeSet::new();
        let mut old_symbol_names_by_file: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut old_swift_modules: BTreeSet<String> = BTreeSet::new();
        let mut py_init_touched = false;
        let mut rust_file_set_changed = false;

        let changed_extractions: Vec<&Extraction> = all_extractions
            .iter()
            .filter(|ext| changed_paths.contains(&ext.file_path))
            .collect();

        for path in deleted_paths.iter().chain(changed_paths.iter()) {
            if path.ends_with("/__init__.py") || path == "__init__.py" {
                py_init_touched = true;
            }
            if let Some(journal) = self.incremental.file_journals.get(path) {
                touched_families.insert(journal.family);
                touched_languages.insert(journal.language.clone());
                if journal.has_exports {
                    exports_touched = true;
                }
                old_type_names.extend(journal.declared_type_names.iter().cloned());
                old_symbol_names_by_file
                    .insert(path.clone(), journal.declared_symbol_names.clone());
                old_swift_modules.extend(journal.swift_modules.iter().cloned());
                if deleted_paths.contains(path) && journal.family == LangFamily::Rust {
                    rust_file_set_changed = true;
                }
            } else if changed_paths.contains(path) {
                file_set_changed = true;
            }
            old_default_exports.insert(path.clone(), self.default_exports.get(path).cloned());
        }

        for ext in &changed_extractions {
            let fam = LangFamily::from_lang(&ext.language);
            touched_families.insert(fam);
            touched_languages.insert(ext.language.clone());
            if !ext.exports.is_empty() {
                exports_touched = true;
            }
            if !self.incremental.file_journals.contains_key(&ext.file_path)
                && fam == LangFamily::Rust
            {
                rust_file_set_changed = true;
            }
        }

        // Step 1: Unindex all deleted and changed files.
        for path in deleted_paths.iter().chain(changed_paths.iter()) {
            self.unindex_file(path);
        }

        // Step 2: Run Pass 1 only on changed files.
        let mut touched_symbol_keys: BTreeSet<String> = BTreeSet::new();
        let mut touched_type_method_keys: BTreeSet<(LangFamily, String, String)> = BTreeSet::new();
        let mut touched_type_field_keys: BTreeSet<(LangFamily, String, String)> = BTreeSet::new();
        let mut touched_selector_keys: BTreeSet<String> = BTreeSet::new();
        let mut touched_rust_blanket_keys: BTreeSet<String> = BTreeSet::new();
        let mut touched_go_pkg_sym_keys: BTreeSet<(String, String, String)> = BTreeSet::new();
        let mut touched_go_pkg_method_keys: BTreeSet<(String, String, String)> = BTreeSet::new();
        let mut touched_swift_mod_sym_keys: BTreeSet<(String, String)> = BTreeSet::new();
        let mut touched_swift_alias_keys: BTreeSet<String> = BTreeSet::new();
        let mut new_type_names: BTreeSet<String> = BTreeSet::new();
        let mut new_swift_modules: BTreeSet<String> = BTreeSet::new();
        let mut symbols_changed = file_set_changed;
        let mut default_exports_changed = file_set_changed;

        for ext in &changed_extractions {
            self.register_file_path_universe(&ext.file_path);
            self.index_file_pass1(ext, false);
            if let Some(journal) = self.incremental.file_journals.get(&ext.file_path) {
                touched_symbol_keys.extend(journal.symbol_index_keys.iter().cloned());
                touched_type_method_keys.extend(journal.type_methods_keys.iter().cloned());
                touched_type_field_keys.extend(journal.type_fields_keys.iter().cloned());
                touched_selector_keys.extend(journal.selector_keys.iter().cloned());
                touched_rust_blanket_keys.extend(journal.rust_blanket_keys.iter().cloned());
                touched_go_pkg_sym_keys.extend(journal.go_pkg_sym_keys.iter().cloned());
                touched_go_pkg_method_keys.extend(journal.go_pkg_method_keys.iter().cloned());
                touched_swift_mod_sym_keys.extend(journal.swift_module_sym_keys.iter().cloned());
                touched_swift_alias_keys.extend(journal.swift_type_alias_keys.iter().cloned());
                new_type_names.extend(journal.declared_type_names.iter().cloned());
                new_swift_modules.extend(journal.swift_modules.iter().cloned());
                if old_symbol_names_by_file.get(&ext.file_path)
                    != Some(&journal.declared_symbol_names)
                {
                    symbols_changed = true;
                }
            }
            if old_default_exports
                .get(&ext.file_path)
                .and_then(|v| v.as_deref())
                != self.default_exports.get(&ext.file_path).map(String::as_str)
            {
                default_exports_changed = true;
            }
        }

        // Keep touched multi-file Vec buckets sorted by file_path to match
        // `index_extractions` on sorted input.
        let kotlin_touched = touched_families.contains(&LangFamily::Kotlin);
        for key in &touched_symbol_keys {
            if kotlin_touched {
                self.reconcile_kotlin_aliases_for_key(key);
            } else if let Some(hits) = self.symbol_index.get_mut(key) {
                hits.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
        for key in &touched_type_method_keys {
            if let Some(hits) = self.type_methods.get_mut(key) {
                hits.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
        for key in &touched_type_field_keys {
            if let Some(hits) = self.type_fields.get_mut(key) {
                hits.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
        for key in &touched_selector_keys {
            if let Some(hits) = self.selector_symbols.get_mut(key) {
                hits.sort_by(|a, b| a.file.cmp(&b.file));
            }
        }
        for key in &touched_rust_blanket_keys {
            if let Some(hits) = self.rust_blanket_methods.get_mut(key) {
                hits.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
        for key in &touched_go_pkg_sym_keys {
            if let Some(hits) = self.go_package_symbols.get_mut(key) {
                hits.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
        for key in &touched_go_pkg_method_keys {
            if let Some(hits) = self.go_package_methods.get_mut(key) {
                hits.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
        for key in &touched_swift_mod_sym_keys {
            if let Some(hits) = self.swift_module_symbols.get_mut(key) {
                hits.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
        for alias_name in &touched_swift_alias_keys {
            if let Some(by_file) = self.incremental.swift_type_aliases_by_name.get(alias_name) {
                let rebuilt: Vec<_> = by_file.values().flatten().cloned().collect();
                self.swift_type_aliases.insert(alias_name.clone(), rebuilt);
            }
        }

        // Step 3: Update language-specific corpus sub-indexes ONLY for touched languages.
        if py_init_touched && file_set_changed {
            self.rebuild_py_package_parents();
        }
        let rust_touched = touched_families.contains(&LangFamily::Rust);
        if rust_file_set_changed {
            self.rebuild_rust_crate_roots();
        }
        if touched_families.contains(&LangFamily::Go) {
            self.go_model.finalize_after_patch();
        }
        let jvm_touched = touched_languages
            .iter()
            .any(|l| matches!(l.as_str(), "java" | "kotlin" | "scala"));
        if jvm_touched {
            self.rebuild_jvm_tables(all_extractions);
        }
        if touched_families.contains(&LangFamily::CStyle) {
            self.cpp_index.clear();
            self.index_cpp_extractions(all_extractions);
        }
        if touched_languages.contains("csharp") {
            self.csharp_index.clear();
            self.index_csharp_extractions(all_extractions);
        }
        if touched_languages.contains("php") {
            self.php_index.clear();
            self.index_php_extractions(all_extractions);
        }

        // Step 4: Intermediate cross-file tables (only when affected).
        let mut reexports_recomputed = false;
        if rust_touched {
            // Reset `rust_site_scope` for Rust files so `apply_rust_macro_facts`
            // never stacks on prior macro facts.
            self.rust_site_scope.clear();
            for ext in all_extractions.iter().filter(|e| e.language == "rust") {
                self.rust_site_scope.insert(
                    ext.file_path.clone(),
                    super::rust_site_scope::RustFileScope::build(ext),
                );
            }
            self.rebuild_rust_and_reexport_tables(all_extractions);
            reexports_recomputed = true;
        } else if file_set_changed || exports_touched || symbols_changed {
            // Recompute reexport chains when exports, file set, or symbols changed.
            let (chains, public_cutoff, glob_collisions) =
                self.compute_reexport_chains(all_extractions);
            self.reexport_chains.replace(chains);
            self.rust_glob_collisions.replace(glob_collisions);
            self.demote_restricted_rust_chains();
            let restricted = self.compute_rust_restricted_reexports(all_extractions);
            self.rust_restricted_reexports.replace(restricted.hops);
            self.rust_restricted_module_globs
                .replace(restricted.module_globs);
            self.rust_glob_collisions.replace(restricted.collisions);
            self.reexport_glob_cutoff
                .set(Self::merge_glob_cutoffs(public_cutoff, restricted.cutoff));
            reexports_recomputed = true;
        }

        // Step 5: Determine which files need Pass 2 re-indexing.
        let type_names_changed: BTreeSet<String> = old_type_names
            .symmetric_difference(&new_type_names)
            .cloned()
            .collect();
        let swift_modules_changed = touched_families.contains(&LangFamily::Swift)
            && (symbols_changed || old_swift_modules != new_swift_modules);

        let mut pass2_targets: BTreeSet<String> = changed_paths.clone();
        let need_dependent_scan = file_set_changed
            || symbols_changed
            || default_exports_changed
            || reexports_recomputed
            || !type_names_changed.is_empty()
            || swift_modules_changed
            || rust_touched;

        if need_dependent_scan {
            let touched_paths: BTreeSet<&str> = changed_paths
                .iter()
                .chain(deleted_paths.iter())
                .map(String::as_str)
                .collect();
            for ext in all_extractions {
                if pass2_targets.contains(&ext.file_path) {
                    continue;
                }
                let fam = LangFamily::from_lang(&ext.language);
                if !touched_families.contains(&fam) {
                    continue;
                }
                let depends = (rust_touched && fam == LangFamily::Rust)
                    || (swift_modules_changed && fam == LangFamily::Swift)
                    || file_set_changed
                    || reexports_recomputed
                    || default_exports_changed
                    || (!type_names_changed.is_empty()
                        && ext.references.iter().any(|r| {
                            r.assigned_to.is_some() && type_names_changed.contains(&r.name)
                        }))
                    || (symbols_changed
                        && self.import_bindings.get(&ext.file_path).is_some_and(|m| {
                            m.values()
                                .any(|(target, _)| touched_paths.contains(target.as_str()))
                        }));
                if depends {
                    pass2_targets.insert(ext.file_path.clone());
                }
            }
        }

        // Unindex Pass 2 for dependent files (changed files were already unindexed in Step 1).
        for path in &pass2_targets {
            if !changed_paths.contains(path) {
                self.unindex_file_pass2(path);
            }
        }

        let ctx = self.build_pass2_corpus_ctx();
        for ext in all_extractions {
            if pass2_targets.contains(&ext.file_path) {
                self.index_file_pass2(ext, &ctx);
            }
        }
        if touched_families.contains(&LangFamily::Swift) {
            for ext in all_extractions {
                if LangFamily::from_lang(&ext.language) == LangFamily::Swift {
                    self.index_swift_static_property_initializers(ext);
                }
            }
        }
        self.refresh_bucket_fingerprints();

        PatchReport {
            pass2_reindexed: pass2_targets,
            full_resolve_required: file_set_changed,
        }
    }
}

#[cfg(all(test, feature = "parse"))]
mod tests {
    use super::*;
    use devmap_extract::extract_file;

    /// Assert exact field-by-field parity across all 60+ Resolver tables
    /// between an incrementally patched `Resolver` and a freshly indexed one.
    fn assert_resolver_parity(patched: &Resolver, fresh: &Resolver, context: &str) {
        assert_eq!(
            patched.file_symbols, fresh.file_symbols,
            "{context}: file_symbols"
        );
        assert_eq!(
            patched.symbol_index, fresh.symbol_index,
            "{context}: symbol_index"
        );
        assert_eq!(
            patched.selector_symbols.keys().collect::<Vec<_>>(),
            fresh.selector_symbols.keys().collect::<Vec<_>>(),
            "{context}: selector_symbols keys"
        );
        for (k, v) in fresh.selector_symbols.as_untracked() {
            let pv = patched.selector_symbols.get(k).unwrap();
            let p_pairs: Vec<(&str, bool)> = pv
                .iter()
                .map(|d| (d.file.as_str(), d.in_global_sheet))
                .collect();
            let f_pairs: Vec<(&str, bool)> = v
                .iter()
                .map(|d| (d.file.as_str(), d.in_global_sheet))
                .collect();
            assert_eq!(p_pairs, f_pairs, "{context}: selector_symbols[{k}]");
        }
        assert_eq!(
            patched.entry_names, fresh.entry_names,
            "{context}: entry_names"
        );
        assert_eq!(
            patched.files_by_dir, fresh.files_by_dir,
            "{context}: files_by_dir"
        );
        assert_eq!(
            patched.py_files_by_name, fresh.py_files_by_name,
            "{context}: py_files_by_name"
        );
        assert_eq!(
            patched.path_module_bindings, fresh.path_module_bindings,
            "{context}: path_module_bindings"
        );
        assert_eq!(
            patched.py_search_dirs.keys().collect::<Vec<_>>(),
            fresh.py_search_dirs.keys().collect::<Vec<_>>(),
            "{context}: py_search_dirs"
        );
        assert_eq!(
            patched.rust_crate_roots, fresh.rust_crate_roots,
            "{context}: rust_crate_roots"
        );
        assert_eq!(
            patched.rust_crate_dep_roots, fresh.rust_crate_dep_roots,
            "{context}: rust_crate_dep_roots"
        );
        assert_eq!(
            patched.rust_declared_roots, fresh.rust_declared_roots,
            "{context}: rust_declared_roots"
        );
        assert_eq!(
            patched.rust_declared_libs, fresh.rust_declared_libs,
            "{context}: rust_declared_libs"
        );
        assert_eq!(
            patched.py_package_parents, fresh.py_package_parents,
            "{context}: py_package_parents"
        );
        assert_eq!(
            patched.rust_signatures, fresh.rust_signatures,
            "{context}: rust_signatures"
        );
        assert_eq!(
            patched.unexported_symbols, fresh.unexported_symbols,
            "{context}: unexported_symbols"
        );
        assert_eq!(
            patched.reexport_chains, fresh.reexport_chains,
            "{context}: reexport_chains"
        );
        assert_eq!(
            patched.reexport_glob_cutoff, fresh.reexport_glob_cutoff,
            "{context}: reexport_glob_cutoff"
        );
        assert_eq!(
            patched.rust_glob_collisions, fresh.rust_glob_collisions,
            "{context}: rust_glob_collisions"
        );
        assert_eq!(
            patched.rust_restricted_claims, fresh.rust_restricted_claims,
            "{context}: rust_restricted_claims"
        );
        assert_eq!(
            patched.rust_module_globs, fresh.rust_module_globs,
            "{context}: rust_module_globs"
        );
        assert_eq!(
            patched.rust_opaque_publishers, fresh.rust_opaque_publishers,
            "{context}: rust_opaque_publishers"
        );
        assert_eq!(
            patched.rust_crate_of_file, fresh.rust_crate_of_file,
            "{context}: rust_crate_of_file"
        );
        assert_eq!(
            patched.rust_scope_globs, fresh.rust_scope_globs,
            "{context}: rust_scope_globs"
        );
        assert_eq!(
            patched.rust_scope_named, fresh.rust_scope_named,
            "{context}: rust_scope_named"
        );
        assert_eq!(
            patched.default_exports, fresh.default_exports,
            "{context}: default_exports"
        );
        assert_eq!(
            patched.receiver_types, fresh.receiver_types,
            "{context}: receiver_types"
        );
        assert_eq!(
            patched.scoped_receiver_types, fresh.scoped_receiver_types,
            "{context}: scoped_receiver_types"
        );
        assert_eq!(
            patched.poisoned_receiver_keys, fresh.poisoned_receiver_keys,
            "{context}: poisoned_receiver_keys"
        );
        assert_eq!(
            patched.type_methods, fresh.type_methods,
            "{context}: type_methods"
        );
        assert_eq!(
            patched.type_fields, fresh.type_fields,
            "{context}: type_fields"
        );
        assert_eq!(
            patched.supertypes, fresh.supertypes,
            "{context}: supertypes"
        );
        assert_eq!(patched.subtypes, fresh.subtypes, "{context}: subtypes");
        assert_eq!(
            patched.ruby_mixin_includers, fresh.ruby_mixin_includers,
            "{context}: ruby_mixin_includers"
        );
        assert_eq!(
            patched.python_bases, fresh.python_bases,
            "{context}: python_bases"
        );
        assert_eq!(
            patched.python_import_binds, fresh.python_import_binds,
            "{context}: python_import_binds"
        );
        assert_eq!(
            patched.python_decorated, fresh.python_decorated,
            "{context}: python_decorated"
        );
        assert_eq!(
            patched.python_class_enclosers, fresh.python_class_enclosers,
            "{context}: python_class_enclosers"
        );
        assert_eq!(
            patched.python_dynamic_all, fresh.python_dynamic_all,
            "{context}: python_dynamic_all"
        );
        assert_eq!(
            patched.python_scoped_import_bindings, fresh.python_scoped_import_bindings,
            "{context}: python_scoped_import_bindings"
        );
        assert_eq!(
            patched.python_ambiguous_scoped_imports, fresh.python_ambiguous_scoped_imports,
            "{context}: python_ambiguous_scoped_imports"
        );
        assert_eq!(
            patched.import_bindings, fresh.import_bindings,
            "{context}: import_bindings"
        );
        assert_eq!(
            patched.cstyle_included_files, fresh.cstyle_included_files,
            "{context}: cstyle_included_files"
        );
        assert_eq!(
            patched.value_imports, fresh.value_imports,
            "{context}: value_imports"
        );
        assert_eq!(
            patched.module_value_types, fresh.module_value_types,
            "{context}: module_value_types"
        );
        assert_eq!(
            patched.inert_values, fresh.inert_values,
            "{context}: inert_values"
        );
        assert_eq!(
            patched.star_export_files, fresh.star_export_files,
            "{context}: star_export_files"
        );
        assert_eq!(
            patched.module_value_members, fresh.module_value_members,
            "{context}: module_value_members"
        );
        assert_eq!(
            patched.return_types, fresh.return_types,
            "{context}: return_types"
        );
        assert_eq!(
            patched.module_value_factories, fresh.module_value_factories,
            "{context}: module_value_factories"
        );
        assert_eq!(
            patched.declared_types, fresh.declared_types,
            "{context}: declared_types"
        );
        assert_eq!(
            patched.external_imports, fresh.external_imports,
            "{context}: external_imports"
        );
        assert_eq!(
            patched.unindexed_local_imports, fresh.unindexed_local_imports,
            "{context}: unindexed_local_imports"
        );
        assert_eq!(
            patched.external_module_roots, fresh.external_module_roots,
            "{context}: external_module_roots"
        );
        assert_eq!(
            patched.local_module_roots, fresh.local_module_roots,
            "{context}: local_module_roots"
        );
        assert_eq!(
            patched.qualified_names, fresh.qualified_names,
            "{context}: qualified_names"
        );
        assert_eq!(
            patched.shared_identities, fresh.shared_identities,
            "{context}: shared_identities"
        );
        assert_eq!(
            patched.symbol_parents, fresh.symbol_parents,
            "{context}: symbol_parents"
        );
        assert_eq!(
            patched.scope_children, fresh.scope_children,
            "{context}: scope_children"
        );
        assert_eq!(
            patched.go_package_by_file, fresh.go_package_by_file,
            "{context}: go_package_by_file"
        );
        assert_eq!(
            patched.go_package_symbols, fresh.go_package_symbols,
            "{context}: go_package_symbols"
        );
        assert_eq!(
            patched.go_package_methods, fresh.go_package_methods,
            "{context}: go_package_methods"
        );
        assert_eq!(
            patched.go_package_member_vetoes, fresh.go_package_member_vetoes,
            "{context}: go_package_member_vetoes"
        );
        assert_eq!(
            patched.go_package_dirs_unvouched, fresh.go_package_dirs_unvouched,
            "{context}: go_package_dirs_unvouched"
        );
        assert_eq!(
            patched.declaration_loss_scopes, fresh.declaration_loss_scopes,
            "{context}: declaration_loss_scopes"
        );
        assert_eq!(
            patched.go_constrained_files, fresh.go_constrained_files,
            "{context}: go_constrained_files"
        );
        assert_eq!(
            patched.swift_module_by_file, fresh.swift_module_by_file,
            "{context}: swift_module_by_file"
        );
        assert_eq!(
            patched.jvm_package_by_file, fresh.jvm_package_by_file,
            "{context}: jvm_package_by_file"
        );
        assert_eq!(
            patched.swift_type_aliases, fresh.swift_type_aliases,
            "{context}: swift_type_aliases"
        );
        assert_eq!(
            patched.kotlin_fn_facts, fresh.kotlin_fn_facts,
            "{context}: kotlin_fn_facts"
        );
        assert_eq!(
            patched.kotlin_binding_type_args, fresh.kotlin_binding_type_args,
            "{context}: kotlin_binding_type_args"
        );
        assert_eq!(
            patched.py_facts_extracted, fresh.py_facts_extracted,
            "{context}: py_facts_extracted"
        );
        assert_eq!(
            patched.py_local_rebindings, fresh.py_local_rebindings,
            "{context}: py_local_rebindings"
        );
        assert_eq!(
            patched.py_multi_bound_locals, fresh.py_multi_bound_locals,
            "{context}: py_multi_bound_locals"
        );
        assert_eq!(
            patched.py_callable_params, fresh.py_callable_params,
            "{context}: py_callable_params"
        );
        assert_eq!(
            patched.py_attr_assigns, fresh.py_attr_assigns,
            "{context}: py_attr_assigns"
        );
        assert_eq!(
            patched.py_tuple_unpacks, fresh.py_tuple_unpacks,
            "{context}: py_tuple_unpacks"
        );
        assert_eq!(
            patched.py_return_shapes, fresh.py_return_shapes,
            "{context}: py_return_shapes"
        );
        assert_eq!(
            patched.py_fixtures, fresh.py_fixtures,
            "{context}: py_fixtures"
        );
        assert_eq!(
            patched.py_fixture_functions, fresh.py_fixture_functions,
            "{context}: py_fixture_functions"
        );
        assert_eq!(
            patched.py_parametrized_params, fresh.py_parametrized_params,
            "{context}: py_parametrized_params"
        );
        assert_eq!(
            patched.bucket_fingerprints, fresh.bucket_fingerprints,
            "{context}: bucket_fingerprints"
        );
        assert_eq!(
            patched.swift_unassigned_type_mentions, fresh.swift_unassigned_type_mentions,
            "{context}: swift_unassigned_type_mentions"
        );
        assert_eq!(
            patched.swift_type_header_mentions, fresh.swift_type_header_mentions,
            "{context}: swift_type_header_mentions"
        );
        assert_eq!(
            patched.jvm_package_symbols, fresh.jvm_package_symbols,
            "{context}: jvm_package_symbols"
        );
        assert_eq!(
            patched.field_initializers, fresh.field_initializers,
            "{context}: field_initializers"
        );
        assert_eq!(
            patched.swift_module_files, fresh.swift_module_files,
            "{context}: swift_module_files"
        );
        assert_eq!(
            patched.swift_module_symbols, fresh.swift_module_symbols,
            "{context}: swift_module_symbols"
        );
        assert_eq!(
            patched.scope_locals, fresh.scope_locals,
            "{context}: scope_locals"
        );
        assert_eq!(
            patched.rust_inline_modules, fresh.rust_inline_modules,
            "{context}: rust_inline_modules"
        );
        assert_eq!(
            patched.rust_import_targets, fresh.rust_import_targets,
            "{context}: rust_import_targets"
        );
        assert_eq!(
            patched.rust_cfg_bodies, fresh.rust_cfg_bodies,
            "{context}: rust_cfg_bodies"
        );
        assert_eq!(
            patched.rust_interim_files, fresh.rust_interim_files,
            "{context}: rust_interim_files"
        );
        assert_eq!(
            patched.rust_impl_row_files, fresh.rust_impl_row_files,
            "{context}: rust_impl_row_files"
        );
        assert_eq!(
            patched.rust_aliased_names, fresh.rust_aliased_names,
            "{context}: rust_aliased_names"
        );
        assert_eq!(
            patched.uppercase_local_names, fresh.uppercase_local_names,
            "{context}: uppercase_local_names"
        );
        assert_eq!(
            patched.rust_deref_targets, fresh.rust_deref_targets,
            "{context}: rust_deref_targets"
        );
        assert_eq!(
            patched.rust_blanket_methods, fresh.rust_blanket_methods,
            "{context}: rust_blanket_methods"
        );
        assert_eq!(
            patched.max_indexed_path_depth, fresh.max_indexed_path_depth,
            "{context}: max_indexed_path_depth"
        );
        assert_eq!(
            patched.unique_basename, fresh.unique_basename,
            "{context}: unique_basename"
        );
    }

    fn extract_sorted(files: &BTreeMap<String, String>) -> Vec<Extraction> {
        files
            .iter()
            .map(|(path, src)| extract_file(path, src))
            .collect()
    }

    /// Deterministic xorshift64 PRNG for reproducible differential fuzzing.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn range(&mut self, max: usize) -> usize {
            (self.next() as usize) % max
        }
    }

    #[test]
    fn incremental_patch_differential_fuzz_across_languages() {
        // Multi-language corpus exercising Rust, TS/JS (with barrels & inert values),
        // Python (with __init__.py, inheritance, self.field), Go, Java, Kotlin
        // (with typealias shadowing), Swift, C++, C#, and CSS/HTML.
        let mut corpus: BTreeMap<String, String> = BTreeMap::from([
            (
                "crates/app/src/lib.rs".into(),
                "pub mod util;\npub use util::helper;\npub struct Service;\nimpl Service { pub fn run(&self) { util::helper(); } }\n".into(),
            ),
            (
                "crates/app/src/util.rs".into(),
                "pub fn helper() -> usize { 1 }\npub struct Boxed(pub crate::Service);\nimpl std::ops::Deref for Boxed { type Target = crate::Service; fn deref(&self) -> &Self::Target { &self.0 } }\n".into(),
            ),
            (
                "web/src/impl.ts".into(),
                "export const LIMIT = 42;\nexport class Client { fetch() { return LIMIT; } }\nexport function makeClient() { return new Client(); }\nexport default Client;\n".into(),
            ),
            (
                "web/src/index.ts".into(),
                "export { Client, makeClient, LIMIT } from './impl';\nexport * from './impl';\n".into(),
            ),
            (
                "web/src/app.ts".into(),
                "import DefaultClient, { makeClient, LIMIT } from './index';\nexport function boot() { const c = new DefaultClient(); c.fetch(); makeClient(); return LIMIT; }\n".into(),
            ),
            (
                "py/pkg/__init__.py".into(),
                "from .core import Engine\n".into(),
            ),
            (
                "py/pkg/core.py".into(),
                "class Base:\n    def ping(self):\n        return 1\nclass Engine(Base):\n    def __init__(self):\n        self.base = Base()\n    def run(self):\n        return self.ping()\n".into(),
            ),
            (
                "py/app.py".into(),
                "from pkg import Engine\ndef main():\n    e = Engine()\n    e.run()\n".into(),
            ),
            (
                "go/svc/types.go".into(),
                "package svc\ntype Runner interface { Run() }\ntype Worker struct{}\nfunc (w *Worker) Run() { w.step() }\nfunc (w *Worker) step() {}\n".into(),
            ),
            (
                "go/svc/entry.go".into(),
                "package svc\nfunc Start(w *Worker) { w.Run() }\n".into(),
            ),
            (
                "jvm/src/com/example/Base.java".into(),
                "package com.example;\npublic class Base { public void work() {} }\n".into(),
            ),
            (
                "jvm/src/com/example/Child.java".into(),
                "package com.example;\npublic class Child extends Base { public void go() { work(); } }\n".into(),
            ),
            (
                "kt/src/com/example/Types.kt".into(),
                "package com.example\ntypealias Alias = Int\nclass Holder { fun act() {} }\n".into(),
            ),
            (
                "Sources/Kit/Core.swift".into(),
                "public typealias Millis = Int\npublic class Tracker { public func mark() {} }\n".into(),
            ),
            (
                "Sources/App/Main.swift".into(),
                "import Kit\nfunc start() { let t = Tracker(); t.mark() }\n".into(),
            ),
            (
                "cpp/math.hpp".into(),
                "namespace math { class Vec { public: int len(); }; }\n".into(),
            ),
            (
                "cpp/math.cpp".into(),
                "#include \"math.hpp\"\nusing namespace math;\nint use(Vec v) { return v.len(); }\n".into(),
            ),
            (
                "cs/App.cs".into(),
                "namespace Demo { public class Svc { public void Ping() {} } }\n".into(),
            ),
            (
                "web/styles/app.css".into(),
                ".nav-item { color: red; }\n".into(),
            ),
        ]);

        let initial = extract_sorted(&corpus);
        let mut patched = Resolver::new();
        patched.index_extractions(&initial);

        let mut fresh = Resolver::new();
        fresh.index_extractions(&initial);
        assert_resolver_parity(&patched, &fresh, "initial");

        // Variants per file to exercise body edits, symbol adds/removes,
        // export/barrel changes, heritage changes, and class shadowing.
        let variants: Vec<(&str, Vec<&str>)> = vec![
            (
                "crates/app/src/util.rs",
                vec![
                    "pub fn helper() -> usize { 2 }\npub fn extra() -> usize { helper() }\n",
                    "pub fn helper() -> usize { 3 }\npub struct Boxed(pub crate::Service);\nimpl std::ops::Deref for Boxed { type Target = crate::Service; fn deref(&self) -> &Self::Target { &self.0 } }\n",
                ],
            ),
            (
                "web/src/impl.ts",
                vec![
                    "export const LIMIT = 99;\nexport class Client { fetch() { return LIMIT; } ping() {} }\nexport function makeClient() { return new Client(); }\nexport default Client;\n",
                    "export class Client { fetch() { return 0; } }\nexport class AltClient extends Client { fetch() { return 1; } }\nexport function makeClient() { return new AltClient(); }\nexport default AltClient;\n",
                ],
            ),
            (
                "web/src/app.ts",
                vec![
                    "import DefaultClient, { makeClient } from './index';\nexport function boot() { const c = new DefaultClient(); c.fetch(); return makeClient(); }\n",
                    "import { Client } from './impl';\nexport function boot() { const c = new Client(); c.fetch(); }\n",
                ],
            ),
            (
                "py/pkg/core.py",
                vec![
                    "class Base:\n    def ping(self):\n        return 2\nclass Engine(Base):\n    def run(self):\n        return self.ping()\n",
                    "class Base:\n    def ping(self):\n        return 1\nclass Engine(Base):\n    def __init__(self):\n        self.base = Base()\n    def run(self):\n        return self.ping()\n    def stop(self):\n        pass\n",
                ],
            ),
            (
                "go/svc/types.go",
                vec![
                    "package svc\ntype Runner interface { Run() }\ntype Worker struct{ id int }\nfunc (w *Worker) Run() { w.step() }\nfunc (w *Worker) step() {}\nfunc Helper() {}\n",
                    "package svc\ntype Worker struct{}\nfunc (w *Worker) Run() {}\n",
                ],
            ),
            (
                "kt/src/com/example/Types.kt",
                vec![
                    "package com.example\ntypealias Alias = Int\nclass Alias\nclass Holder { fun act() {} }\n",
                    "package com.example\ntypealias Alias = Int\nclass Holder { fun act() {} fun act2() {} }\n",
                ],
            ),
            (
                "Sources/Kit/Core.swift",
                vec![
                    "public typealias Seconds = Int\npublic class Tracker { public func mark() {} public func reset() {} }\n",
                    "public typealias Millis = Int\npublic class Tracker { public func mark() {} }\n",
                ],
            ),
            (
                "cpp/math.cpp",
                vec![
                    "#include \"math.hpp\"\nint use(math::Vec v) { return v.len(); }\n",
                    "#include \"math.hpp\"\nusing namespace math;\nint use(Vec v) { return v.len(); }\n",
                ],
            ),
            (
                "cs/App.cs",
                vec![
                    "namespace Demo { public class Svc { public void Ping() {} public void Pong() {} } }\n",
                    "namespace Demo { public class Svc { public void Ping() {} } }\n",
                ],
            ),
            (
                "web/styles/app.css",
                vec![
                    ".nav-item { color: blue; }\n.badge { color: green; }\n",
                    ".nav-item { color: red; }\n",
                ],
            ),
        ];

        let mut rng = Rng(0xDEADBEEF_CAFEBABE);
        for round in 0..35 {
            let mut changed = BTreeSet::new();
            let mut deleted = BTreeSet::new();

            match rng.range(5) {
                // Single-file or multi-file edit
                0..=2 => {
                    let count = 1 + rng.range(2);
                    for _ in 0..count {
                        let (path, choices) = &variants[rng.range(variants.len())];
                        let next_src = choices[rng.range(choices.len())];
                        corpus.insert((*path).to_string(), next_src.to_string());
                        changed.insert((*path).to_string());
                    }
                }
                // Add a new file
                3 => {
                    let path = format!("web/src/extra_{}.ts", rng.range(3));
                    let src = format!(
                        "import {{ Client }} from './index';\nexport function fn_{round}() {{ return new Client().fetch(); }}\n"
                    );
                    corpus.insert(path.clone(), src);
                    changed.insert(path);
                }
                // Delete a temporary file if present, else edit a random file
                _ => {
                    let candidate = format!("web/src/extra_{}.ts", rng.range(3));
                    if corpus.remove(&candidate).is_some() {
                        deleted.insert(candidate);
                    } else {
                        let (path, choices) = &variants[rng.range(variants.len())];
                        let next_src = choices[rng.range(choices.len())];
                        corpus.insert((*path).to_string(), next_src.to_string());
                        changed.insert((*path).to_string());
                    }
                }
            }

            let extractions = extract_sorted(&corpus);
            patched.patch_extractions(&extractions, &changed, &deleted);

            let mut fresh = Resolver::new();
            fresh.index_extractions(&extractions);

            let label = format!("round {round} (changed={changed:?}, deleted={deleted:?})");
            assert_resolver_parity(&patched, &fresh, &label);

            let patched_res = patched.resolve_all(&extractions).expect("patched resolve");
            let fresh_res = fresh.resolve_all(&extractions).expect("fresh resolve");
            assert_eq!(
                serde_json::to_value(&patched_res.edges).unwrap(),
                serde_json::to_value(&fresh_res.edges).unwrap(),
                "{label}: edges"
            );
            assert_eq!(
                serde_json::to_value(&patched_res.unresolved).unwrap(),
                serde_json::to_value(&fresh_res.unresolved).unwrap(),
                "{label}: unresolved"
            );
            assert_eq!(
                serde_json::to_value(&patched_res.receiver_types).unwrap(),
                serde_json::to_value(&fresh_res.receiver_types).unwrap(),
                "{label}: receiver_types"
            );
            assert_eq!(
                serde_json::to_value(&patched_res.reexport_chains).unwrap(),
                serde_json::to_value(&fresh_res.reexport_chains).unwrap(),
                "{label}: reexport_chains"
            );
        }
    }
}
