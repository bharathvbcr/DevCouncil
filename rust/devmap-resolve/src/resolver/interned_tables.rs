//! Zero-allocation lookup, mutation, and materialization helpers for the
//! interned high-cardinality index tables on [`Resolver`].
//!
//! Every lookup records the exact resolved-string [`deps::bucket_id`] BEFORE
//! checking `self.interner`, so negative lookups record the identical
//! cross-file dependency bucket as the previous `String`-keyed tables.

use std::collections::{BTreeMap, BTreeSet};

use devmap_extract::intern::{PathId, SymbolStrId};
use devmap_extract::model::SymbolKind;

use super::deps::{self, DeclaredSlot, ReceiverKey, TableId};
use super::{IndexedSymbol, PackageDecl, Resolver, RustLocalSummary};
use crate::model::LangFamily;

impl Resolver {
    #[inline]
    pub(super) fn resolve_path(&self, id: PathId) -> &str {
        self.interner.resolve_path(id)
    }

    #[inline]
    pub(super) fn resolve_str(&self, id: SymbolStrId) -> &str {
        self.interner.resolve_str(id)
    }

    /// Text a small tree's updates may add before the interner is rebuilt.
    const INTERNER_SLACK_BYTES: usize = 1 << 20;

    /// Whether updates have added more text to the interner than a full index
    /// left in it, past a fixed allowance.
    ///
    /// An id is a position, so a name no row uses any more cannot be taken out,
    /// and the saved snapshot carries every one. A full index numbers the live
    /// names afresh, so the update asks for one instead of growing further.
    pub(super) fn interner_outgrown(&self) -> bool {
        self.interner.text_bytes()
            > self
                .interner_indexed_bytes
                .saturating_mul(2)
                .saturating_add(Self::INTERNER_SLACK_BYTES)
    }

    /// Diagnostic summary of the resolver's string interner pool:
    /// `(unique_paths, unique_symbols, arena_heap_bytes)`.
    pub fn interner_stats(&self) -> (usize, usize, usize) {
        (
            self.interner.path_count(),
            self.interner.str_count(),
            self.interner.heap_bytes(),
        )
    }

    #[inline]
    pub(super) fn symbol_index_get(&self, name: &str) -> Option<&[IndexedSymbol]> {
        deps::record_bucket(deps::bucket_id(TableId::SymbolIndex, name));
        let id = self.interner.lookup_str(name)?;
        self.symbol_index.as_untracked().get(&id).map(Vec::as_slice)
    }

    #[inline]
    pub(super) fn symbol_index_contains(&self, name: &str) -> bool {
        deps::record_bucket(deps::bucket_id(TableId::SymbolIndex, name));
        let Some(id) = self.interner.lookup_str(name) else {
            return false;
        };
        self.symbol_index.as_untracked().contains_key(&id)
    }

    #[inline]
    pub(super) fn file_symbols_get(&self, path: &str) -> Option<&[SymbolStrId]> {
        deps::record_bucket(deps::bucket_id(TableId::FileSymbols, path));
        let id = self.interner.lookup_path(path)?;
        self.file_symbols.as_untracked().get(&id).map(Vec::as_slice)
    }

    #[inline]
    pub(super) fn file_symbols_contains(&self, path: &str) -> bool {
        deps::record_bucket(deps::bucket_id(TableId::FileSymbols, path));
        let Some(id) = self.interner.lookup_path(path) else {
            return false;
        };
        self.file_symbols.as_untracked().contains_key(&id)
    }

    #[inline]
    pub(super) fn qualified_names_get(&self, file: &str, name: &str) -> Option<Option<&str>> {
        deps::record_bucket(deps::bucket_id(TableId::QualifiedNames, &(file, name)));
        let pid = self.interner.lookup_path(file)?;
        let sid = self.interner.lookup_str(name)?;
        self.qualified_names
            .as_untracked()
            .get(&(pid, sid))
            .map(|opt| opt.map(|id| self.interner.resolve_str(id)))
    }

    #[inline]
    pub(super) fn symbol_parents_get(&self, file: &str, qname: &str) -> Option<&str> {
        deps::record_bucket(deps::bucket_id(TableId::SymbolParents, &(file, qname)));
        let pid = self.interner.lookup_path(file)?;
        let sid = self.interner.lookup_str(qname)?;
        self.symbol_parents
            .as_untracked()
            .get(&(pid, sid))
            .map(|&id| self.interner.resolve_str(id))
    }

    #[inline]
    pub(super) fn scope_children_get(
        &self,
        file: &str,
        parent: &str,
        name: &str,
    ) -> Option<&[(SymbolKind, SymbolStrId)]> {
        deps::record_bucket(deps::bucket_id(
            TableId::ScopeChildren,
            &(file, parent, name),
        ));
        let pid = self.interner.lookup_path(file)?;
        let par_id = self.interner.lookup_str(parent)?;
        let name_id = self.interner.lookup_str(name)?;
        self.scope_children
            .as_untracked()
            .get(&(pid, par_id, name_id))
            .map(Vec::as_slice)
    }

    #[inline]
    pub(super) fn type_methods_get(
        &self,
        family: LangFamily,
        ty: &str,
        member: &str,
    ) -> Option<&[(PathId, SymbolStrId)]> {
        deps::record_bucket(deps::bucket_id(TableId::TypeMethods, &(family, ty, member)));
        let tid = self.interner.lookup_str(ty)?;
        let mid = self.interner.lookup_str(member)?;
        self.type_methods
            .as_untracked()
            .get(&(family, tid, mid))
            .map(Vec::as_slice)
    }

    /// The written return type of a method `type_methods` lists.
    pub(super) fn return_type_of_method(
        &self,
        (file, symbol): (PathId, SymbolStrId),
    ) -> Option<&str> {
        self.return_types_get(self.resolve_path(file), self.resolve_str(symbol))
    }

    #[inline]
    pub(super) fn return_types_get(&self, file: &str, qname: &str) -> Option<&str> {
        deps::record_bucket(deps::bucket_id(TableId::ReturnTypes, &(file, qname)));
        let pid = self.interner.lookup_path(file)?;
        let sid = self.interner.lookup_str(qname)?;
        self.return_types
            .as_untracked()
            .get(&(pid, sid))
            .map(|&id| self.interner.resolve_str(id))
    }

    #[inline]
    pub(super) fn rust_signatures_get(&self, file: &str, qname: &str) -> Option<&str> {
        deps::record_bucket(deps::bucket_id(TableId::RustSignatures, &(file, qname)));
        let pid = self.interner.lookup_path(file)?;
        let sid = self.interner.lookup_str(qname)?;
        self.rust_signatures
            .as_untracked()
            .get(&(pid, sid))
            .map(|&id| self.interner.resolve_str(id))
    }

    #[inline]
    pub(super) fn reexport_chains_get(&self, file: &str, name: &str) -> Option<(&str, &str)> {
        deps::record_bucket(deps::bucket_id(TableId::ReexportChains, &(file, name)));
        let pid = self.interner.lookup_path(file)?;
        let sid = self.interner.lookup_str(name)?;
        let &(tpid, tsid) = self.reexport_chains.as_untracked().get(&(pid, sid))?;
        Some((
            self.interner.resolve_path(tpid),
            self.interner.resolve_str(tsid),
        ))
    }

    #[inline]
    pub(super) fn reexport_chains_contains(&self, file: &str, name: &str) -> bool {
        deps::record_bucket(deps::bucket_id(TableId::ReexportChains, &(file, name)));
        let (Some(pid), Some(sid)) = (
            self.interner.lookup_path(file),
            self.interner.lookup_str(name),
        ) else {
            return false;
        };
        self.reexport_chains
            .as_untracked()
            .contains_key(&(pid, sid))
    }

    #[inline]
    pub(super) fn py_local_rebindings_contains(&self, file: &str, scope: &str, name: &str) -> bool {
        deps::record_bucket(deps::bucket_id(
            TableId::PyLocalRebindings,
            &(file, scope, name),
        ));
        let (Some(pid), Some(sid), Some(nid)) = (
            self.interner.lookup_path(file),
            self.interner.lookup_str(scope),
            self.interner.lookup_str(name),
        ) else {
            return false;
        };
        self.py_local_rebindings
            .as_untracked()
            .contains(&(pid, sid, nid))
    }

    #[inline]
    pub(super) fn py_multi_bound_locals_contains(
        &self,
        file: &str,
        scope: &str,
        name: &str,
    ) -> bool {
        deps::record_bucket(deps::bucket_id(
            TableId::PyMultiBoundLocals,
            &(file, scope, name),
        ));
        let (Some(pid), Some(sid), Some(nid)) = (
            self.interner.lookup_path(file),
            self.interner.lookup_str(scope),
            self.interner.lookup_str(name),
        ) else {
            return false;
        };
        self.py_multi_bound_locals
            .as_untracked()
            .contains(&(pid, sid, nid))
    }

    #[inline]
    pub(super) fn py_callable_params_contains(&self, file: &str, scope: &str, name: &str) -> bool {
        deps::record_bucket(deps::bucket_id(
            TableId::PyCallableParams,
            &(file, scope, name),
        ));
        let (Some(pid), Some(sid), Some(nid)) = (
            self.interner.lookup_path(file),
            self.interner.lookup_str(scope),
            self.interner.lookup_str(name),
        ) else {
            return false;
        };
        self.py_callable_params
            .as_untracked()
            .contains(&(pid, sid, nid))
    }

    #[inline]
    pub(super) fn value_imports_get(&self, file: &str, local: &str) -> Option<(&str, &str)> {
        deps::record_bucket(deps::bucket_id(TableId::ValueImports, &(file, local)));
        let pid = self.interner.lookup_path(file)?;
        let lid = self.interner.lookup_str(local)?;
        let &(tpid, tsid) = self.value_imports.as_untracked().get(&(pid, lid))?;
        Some((
            self.interner.resolve_path(tpid),
            self.interner.resolve_str(tsid),
        ))
    }

    #[inline]
    pub(super) fn value_imports_contains(&self, file: &str, local: &str) -> bool {
        deps::record_bucket(deps::bucket_id(TableId::ValueImports, &(file, local)));
        let (Some(pid), Some(lid)) = (
            self.interner.lookup_path(file),
            self.interner.lookup_str(local),
        ) else {
            return false;
        };
        self.value_imports.as_untracked().contains_key(&(pid, lid))
    }

    #[inline]
    pub(super) fn external_imports_file(
        &self,
        file: &str,
    ) -> Option<&BTreeMap<SymbolStrId, SymbolStrId>> {
        deps::record_bucket(deps::bucket_id(TableId::ExternalImports, file));
        let pid = self.interner.lookup_path(file)?;
        self.external_imports.as_untracked().get(&pid)
    }

    #[inline]
    pub(super) fn external_imports_get(&self, file: &str, local: &str) -> Option<&str> {
        let map = self.external_imports_file(file)?;
        let lid = self.interner.lookup_str(local)?;
        map.get(&lid).map(|&id| self.interner.resolve_str(id))
    }

    #[inline]
    pub(super) fn unindexed_local_imports_file(
        &self,
        file: &str,
    ) -> Option<&BTreeMap<SymbolStrId, SymbolStrId>> {
        deps::record_bucket(deps::bucket_id(TableId::UnindexedLocalImports, file));
        let pid = self.interner.lookup_path(file)?;
        self.unindexed_local_imports.as_untracked().get(&pid)
    }

    #[inline]
    pub(super) fn unindexed_local_imports_get(&self, file: &str, local: &str) -> Option<&str> {
        let map = self.unindexed_local_imports_file(file)?;
        let lid = self.interner.lookup_str(local)?;
        map.get(&lid).map(|&id| self.interner.resolve_str(id))
    }

    #[inline]
    pub(super) fn files_by_dir_get(&self, dir: &str) -> Option<&[PathId]> {
        deps::record_bucket(deps::bucket_id(TableId::FilesByDir, dir));
        let did = self.interner.lookup_str(dir)?;
        self.files_by_dir
            .as_untracked()
            .get(&did)
            .map(Vec::as_slice)
    }

    #[inline]
    pub(super) fn go_package_symbols_get(
        &self,
        dir: &str,
        pkg: &str,
        name: &str,
    ) -> Option<&[PackageDecl]> {
        deps::record_bucket(deps::bucket_id(
            TableId::GoPackageSymbols,
            &(dir, pkg, name),
        ));
        let did = self.interner.lookup_str(dir)?;
        let pid = self.interner.lookup_str(pkg)?;
        let nid = self.interner.lookup_str(name)?;
        self.go_package_symbols
            .as_untracked()
            .get(&(did, pid, nid))
            .map(Vec::as_slice)
    }

    #[inline]
    pub(super) fn go_package_methods_get(
        &self,
        dir: &str,
        pkg: &str,
        name: &str,
    ) -> Option<&[(PathId, SymbolStrId)]> {
        deps::record_bucket(deps::bucket_id(
            TableId::GoPackageMethods,
            &(dir, pkg, name),
        ));
        let did = self.interner.lookup_str(dir)?;
        let pid = self.interner.lookup_str(pkg)?;
        let nid = self.interner.lookup_str(name)?;
        self.go_package_methods
            .as_untracked()
            .get(&(did, pid, nid))
            .map(Vec::as_slice)
    }

    #[inline]
    pub(super) fn jvm_package_symbols_get(
        &self,
        pkg: &str,
        name: &str,
    ) -> Option<&BTreeSet<PathId>> {
        deps::record_bucket(deps::bucket_id(TableId::JvmPackageSymbols, &(pkg, name)));
        let pid = self.interner.lookup_str(pkg)?;
        let nid = self.interner.lookup_str(name)?;
        self.jvm_package_symbols.as_untracked().get(&(pid, nid))
    }

    #[inline]
    pub(super) fn kotlin_binding_type_args_get(
        &self,
        file: &str,
        scope: &str,
        name: &str,
    ) -> Option<&devmap_extract::model::KotlinCallTypeArg> {
        deps::record_bucket(deps::bucket_id(
            TableId::KotlinBindingTypeArgs,
            &(file, scope, name),
        ));
        let pid = self.interner.lookup_path(file)?;
        let sid = self.interner.lookup_str(scope)?;
        let nid = self.interner.lookup_str(name)?;
        self.kotlin_binding_type_args
            .as_untracked()
            .get(&(pid, sid, nid))
    }

    #[inline]
    pub(super) fn swift_module_symbols_get(
        &self,
        module: &str,
        name: &str,
    ) -> Option<&[PackageDecl]> {
        deps::record_bucket(deps::bucket_id(
            TableId::SwiftModuleSymbols,
            &(module, name),
        ));
        let mid = self.interner.lookup_str(module)?;
        let nid = self.interner.lookup_str(name)?;
        self.swift_module_symbols
            .as_untracked()
            .get(&(mid, nid))
            .map(Vec::as_slice)
    }

    #[inline]
    pub(super) fn type_methods_contains(&self, family: LangFamily, ty: &str, member: &str) -> bool {
        deps::record_bucket(deps::bucket_id(TableId::TypeMethods, &(family, ty, member)));
        let (Some(tid), Some(mid)) = (
            self.interner.lookup_str(ty),
            self.interner.lookup_str(member),
        ) else {
            return false;
        };
        self.type_methods
            .as_untracked()
            .contains_key(&(family, tid, mid))
    }

    #[inline]
    pub(super) fn type_fields_get(
        &self,
        family: LangFamily,
        ty: &str,
        member: &str,
    ) -> Option<&[(PathId, SymbolStrId)]> {
        deps::record_bucket(deps::bucket_id(TableId::TypeFields, &(family, ty, member)));
        let tid = self.interner.lookup_str(ty)?;
        let mid = self.interner.lookup_str(member)?;
        self.type_fields
            .as_untracked()
            .get(&(family, tid, mid))
            .map(Vec::as_slice)
    }

    #[inline]
    pub(super) fn type_fields_contains(&self, family: LangFamily, ty: &str, member: &str) -> bool {
        deps::record_bucket(deps::bucket_id(TableId::TypeFields, &(family, ty, member)));
        let (Some(tid), Some(mid)) = (
            self.interner.lookup_str(ty),
            self.interner.lookup_str(member),
        ) else {
            return false;
        };
        self.type_fields
            .as_untracked()
            .contains_key(&(family, tid, mid))
    }

    #[inline]
    pub(super) fn import_bindings_file(
        &self,
        file: &str,
    ) -> Option<&BTreeMap<SymbolStrId, (PathId, SymbolStrId)>> {
        deps::record_bucket(deps::bucket_id(TableId::ImportBindings, file));
        let pid = self.interner.lookup_path(file)?;
        self.import_bindings.as_untracked().get(&pid)
    }

    #[inline]
    pub(super) fn import_bindings_get(&self, file: &str, local: &str) -> Option<(&str, &str)> {
        let map = self.import_bindings_file(file)?;
        let lid = self.interner.lookup_str(local)?;
        let &(target_file, target_sym) = map.get(&lid)?;
        Some((
            self.interner.resolve_path(target_file),
            self.interner.resolve_str(target_sym),
        ))
    }

    #[inline]
    pub(super) fn receiver_types_get(&self, file: &str, var: &str) -> Option<&str> {
        deps::record_bucket(deps::bucket_id(TableId::ReceiverTypes, &(file, var)));
        let pid = self.interner.lookup_path(file)?;
        let vid = self.interner.lookup_str(var)?;
        self.receiver_types
            .as_untracked()
            .get(&(pid, vid))
            .map(|&id| self.interner.resolve_str(id))
    }

    #[inline]
    pub(super) fn receiver_types_contains(&self, file: &str, var: &str) -> bool {
        deps::record_bucket(deps::bucket_id(TableId::ReceiverTypes, &(file, var)));
        let (Some(pid), Some(vid)) = (
            self.interner.lookup_path(file),
            self.interner.lookup_str(var),
        ) else {
            return false;
        };
        self.receiver_types.as_untracked().contains_key(&(pid, vid))
    }

    #[inline]
    pub(super) fn scoped_receiver_types_get(
        &self,
        file: &str,
        scope: &str,
        var: &str,
    ) -> Option<&str> {
        deps::record_bucket(deps::bucket_id(
            TableId::ScopedReceiverTypes,
            &(file, scope, var),
        ));
        let pid = self.interner.lookup_path(file)?;
        let sid = self.interner.lookup_str(scope)?;
        let vid = self.interner.lookup_str(var)?;
        self.scoped_receiver_types
            .as_untracked()
            .get(&(pid, sid, vid))
            .map(|&id| self.interner.resolve_str(id))
    }

    #[inline]
    pub(super) fn scoped_receiver_types_contains(
        &self,
        file: &str,
        scope: &str,
        var: &str,
    ) -> bool {
        deps::record_bucket(deps::bucket_id(
            TableId::ScopedReceiverTypes,
            &(file, scope, var),
        ));
        let (Some(pid), Some(sid), Some(vid)) = (
            self.interner.lookup_path(file),
            self.interner.lookup_str(scope),
            self.interner.lookup_str(var),
        ) else {
            return false;
        };
        self.scoped_receiver_types
            .as_untracked()
            .contains_key(&(pid, sid, vid))
    }

    #[inline]
    pub(super) fn declared_types_get(
        &self,
        file: &str,
        scope: Option<&str>,
        var: &str,
        slot: DeclaredSlot,
    ) -> Option<&str> {
        deps::record_bucket(deps::bucket_id(
            TableId::DeclaredTypes,
            &(file, scope, var, slot),
        ));
        let pid = self.interner.lookup_path(file)?;
        let sid = match scope {
            Some(s) => Some(self.interner.lookup_str(s)?),
            None => None,
        };
        let vid = self.interner.lookup_str(var)?;
        self.declared_types
            .as_untracked()
            .get(&(pid, sid, vid, slot))
            .map(|&id| self.interner.resolve_str(id))
    }

    #[inline]
    pub(super) fn declared_types_contains(
        &self,
        file: &str,
        scope: Option<&str>,
        var: &str,
        slot: DeclaredSlot,
    ) -> bool {
        deps::record_bucket(deps::bucket_id(
            TableId::DeclaredTypes,
            &(file, scope, var, slot),
        ));
        let Some(pid) = self.interner.lookup_path(file) else {
            return false;
        };
        let sid = match scope {
            Some(s) => match self.interner.lookup_str(s) {
                Some(id) => Some(id),
                None => return false,
            },
            None => None,
        };
        let Some(vid) = self.interner.lookup_str(var) else {
            return false;
        };
        self.declared_types
            .as_untracked()
            .contains_key(&(pid, sid, vid, slot))
    }

    #[inline]
    pub(super) fn rust_local_bindings_get(
        &self,
        file: &str,
        scope: &str,
        name: &str,
    ) -> Option<&[(usize, RustLocalSummary)]> {
        deps::record_bucket(deps::bucket_id(
            TableId::RustLocalBindings,
            &(file, scope, name),
        ));
        let pid = self.interner.lookup_path(file)?;
        let sid = self.interner.lookup_str(scope)?;
        let nid = self.interner.lookup_str(name)?;
        self.rust_local_bindings
            .as_untracked()
            .get(&(pid, sid, nid))
            .map(Vec::as_slice)
    }

    #[inline]
    pub(super) fn scope_locals_contains(&self, file: &str, scope: &str, name: &str) -> bool {
        deps::record_bucket(deps::bucket_id(TableId::ScopeLocals, &(file, scope, name)));
        let (Some(pid), Some(sid), Some(nid)) = (
            self.interner.lookup_path(file),
            self.interner.lookup_str(scope),
            self.interner.lookup_str(name),
        ) else {
            return false;
        };
        self.scope_locals.as_untracked().contains(&(pid, sid, nid))
    }

    #[inline]
    pub(super) fn unexported_symbols_contains(&self, file: &str, qname: &str) -> bool {
        deps::record_bucket(deps::bucket_id(TableId::UnexportedSymbols, &(file, qname)));
        let (Some(pid), Some(sid)) = (
            self.interner.lookup_path(file),
            self.interner.lookup_str(qname),
        ) else {
            return false;
        };
        self.unexported_symbols.as_untracked().contains(&(pid, sid))
    }

    pub(super) fn bind_file_receiver(&mut self, file: &str, var: &str, ty: &str) {
        let pid = self.interner.intern_path(file);
        let vid = self.interner.intern_str(var);
        let tid = self.interner.intern_str(ty);
        let pkey = ReceiverKey::file(pid, vid);
        if self.poisoned_receiver_keys.as_untracked().contains(&pkey) {
            return;
        }
        match self.receiver_types.as_untracked().get(&(pid, vid)).copied() {
            None => {
                self.receiver_types.insert((pid, vid), tid);
            }
            Some(existing) if existing == tid => {}
            Some(_) => {
                self.receiver_types.remove(&(pid, vid));
                self.poisoned_receiver_keys.insert(pkey);
            }
        }
    }

    pub(super) fn bind_scoped_receiver(&mut self, file: &str, scope: &str, var: &str, ty: &str) {
        let pid = self.interner.intern_path(file);
        let sid = self.interner.intern_str(scope);
        let vid = self.interner.intern_str(var);
        let tid = self.interner.intern_str(ty);
        let pkey = ReceiverKey::scoped(pid, sid, vid);
        if self.poisoned_receiver_keys.as_untracked().contains(&pkey) {
            return;
        }
        match self
            .scoped_receiver_types
            .as_untracked()
            .get(&(pid, sid, vid))
            .copied()
        {
            None => {
                self.scoped_receiver_types.insert((pid, sid, vid), tid);
            }
            Some(existing) if existing == tid => {}
            Some(_) => {
                self.scoped_receiver_types.remove(&(pid, sid, vid));
                self.poisoned_receiver_keys.insert(pkey);
            }
        }
    }

    pub(super) fn bind_declared_type(
        &mut self,
        file: &str,
        scope: Option<&str>,
        var: &str,
        slot: DeclaredSlot,
        ty: &str,
    ) {
        let pid = self.interner.intern_path(file);
        let sid = scope.map(|s| self.interner.intern_str(s));
        let vid = self.interner.intern_str(var);
        let tid = self.interner.intern_str(ty);
        let pkey = ReceiverKey::declared(pid, sid, vid, slot);
        if self.poisoned_receiver_keys.as_untracked().contains(&pkey) {
            return;
        }
        match self
            .declared_types
            .as_untracked()
            .get(&(pid, sid, vid, slot))
            .copied()
        {
            None => {
                self.declared_types.insert((pid, sid, vid, slot), tid);
            }
            Some(existing) if existing == tid => {}
            Some(_) => {
                self.declared_types.remove(&(pid, sid, vid, slot));
                self.poisoned_receiver_keys.insert(pkey);
            }
        }
    }

    #[inline]
    pub(super) fn poisoned_field_init_contains(
        &self,
        file: &str,
        owner: Option<&str>,
        field: &str,
    ) -> bool {
        deps::record_bucket(deps::bucket_id(
            TableId::PoisonedReceiverKeys,
            &(3u8, file, owner, field),
        ));
        let Some(pid) = self.interner.lookup_path(file) else {
            return false;
        };
        let oid = match owner {
            Some(o) => match self.interner.lookup_str(o) {
                Some(id) => Some(id),
                None => return false,
            },
            None => None,
        };
        let Some(fid) = self.interner.lookup_str(field) else {
            return false;
        };
        self.poisoned_receiver_keys
            .as_untracked()
            .contains(&ReceiverKey::field_init(pid, oid, fid))
    }

    pub(super) fn poison_field_init(&mut self, file: &str, owner: Option<&str>, field: &str) {
        let pid = self.interner.intern_path(file);
        let oid = owner.map(|o| self.interner.intern_str(o));
        let fid = self.interner.intern_str(field);
        self.poisoned_receiver_keys
            .insert(ReceiverKey::field_init(pid, oid, fid));
    }

    /// Materialize `receiver_types` into the legacy `BTreeMap<String, String>`
    /// shape (`"{file}:{var}" -> ty`) for `ResolutionResult`.
    pub(super) fn materialize_receiver_types(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for (&(pid, vid), &tid) in self.receiver_types.as_untracked() {
            let file = self.interner.resolve_path(pid);
            let var = self.interner.resolve_str(vid);
            let ty = self.interner.resolve_str(tid);
            out.insert(format!("{file}:{var}"), ty.to_string());
        }
        out
    }

    /// Materialize `reexport_chains` into the legacy `BTreeMap<String, String>`
    /// shape (`"{file}::{name}" -> "{target_file}::{target_name}"`) for
    /// `ResolutionResult` and `ResolutionSummary`.
    pub(super) fn materialize_reexport_chains(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for (&(pid, sid), &(tpid, tsid)) in self.reexport_chains.as_untracked() {
            let file = self.interner.resolve_path(pid);
            let name = self.interner.resolve_str(sid);
            let target_file = self.interner.resolve_path(tpid);
            let target_name = self.interner.resolve_str(tsid);
            out.insert(
                format!("{file}::{name}"),
                format!("{target_file}::{target_name}"),
            );
        }
        out
    }
}
