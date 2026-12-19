//! Crate-scoped Rust type and derive resolution table.
//!
//! Partitions Rust `struct` / `enum` declarations and `#[derive(...)]` facts by
//! Cargo crate root and module tree so split-file `impl` blocks, tuple-struct
//! projections, and `rust_member_miss` checks resolve within the owning crate
//! without cross-crate name collisions (`State`, `Store`, `Window`, `Node`,
//! `Tree`).
//!
//! All storage uses [`TrackedMap`] with explicit [`TableId`] buckets and sorted,
//! deduplicated entries so incremental cache fingerprints remain deterministic
//! across parallel extraction and resolution runs.

use std::collections::{BTreeMap, BTreeSet};

use devmap_extract::model::{Extraction, SymbolKind};

use super::deps::{BucketMap, TableId, TrackedMap};
use super::rust_site_scope::{RustModuleGraph, NO_MANIFEST};
use crate::model::{LangFamily, UnresolvedClass};

pub(super) struct RustTypeTable {
    /// Rust file path -> sorted, deduplicated crate partition keys.
    crate_keys_of_file: TrackedMap<String, Vec<String>>,
    /// `(crate_key, bare_type_name)` -> sorted, deduplicated `(declaring_file, SymbolKind)`
    /// for Rust `Struct` and `Enum` declarations in that crate.
    types_in_crate: TrackedMap<(String, String), Vec<(String, SymbolKind)>>,
    /// `(declaring_file, bare_type_name)` -> derived trait tail names
    /// (e.g. `"Clone"`, `"Debug"`, `"Default"`).
    derived_traits: TrackedMap<(String, String), BTreeSet<String>>,
    /// Rust file path -> sorted, deduplicated root segments of glob `use`
    /// imports (`use tree_sitter::*;` -> `"tree_sitter"`).
    glob_roots: TrackedMap<String, Vec<String>>,
}

impl Default for RustTypeTable {
    fn default() -> Self {
        Self {
            crate_keys_of_file: TrackedMap::new(TableId::RustTypeTableCrateKeys),
            types_in_crate: TrackedMap::new(TableId::RustTypeTableTypesInCrate),
            derived_traits: TrackedMap::new(TableId::RustTypeTableDerivedTraits),
            glob_roots: TrackedMap::new(TableId::RustTypeTableGlobRoots),
        }
    }
}

impl RustTypeTable {
    pub(super) fn clear(&mut self) {
        self.crate_keys_of_file.clear();
        self.types_in_crate.clear();
        self.derived_traits.clear();
        self.glob_roots.clear();
    }

    pub(super) fn write_fingerprints(&self, out: &mut BucketMap) {
        self.crate_keys_of_file.write_fingerprints(out);
        self.types_in_crate.write_fingerprints(out);
        self.derived_traits.write_fingerprints(out);
        self.glob_roots.write_fingerprints(out);
    }

    pub(super) fn build(
        extractions: &[Extraction],
        module_graph: &RustModuleGraph,
        rust_crate_of_file: &BTreeMap<String, String>,
    ) -> Self {
        let mut table = Self::default();
        let mut crate_keys_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut types_map: BTreeMap<(String, String), Vec<(String, SymbolKind)>> = BTreeMap::new();
        let mut derives_map: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
        let mut glob_roots_map: BTreeMap<String, Vec<String>> = BTreeMap::new();

        for ext in extractions {
            if LangFamily::from_lang(&ext.language) != LangFamily::Rust {
                continue;
            }
            let mut keys = module_graph.crate_roots_of(&ext.file_path);
            if keys.is_empty() {
                if let Some(dir) = rust_crate_of_file
                    .get(&ext.file_path)
                    .filter(|dir| dir.as_str() != NO_MANIFEST)
                {
                    keys.push(format!("manifest:{dir}"));
                } else {
                    keys = module_graph
                        .crate_src_dirs_of(&ext.file_path)
                        .into_iter()
                        .map(|dir| format!("src:{dir}"))
                        .collect();
                }
            }
            keys.sort();
            keys.dedup();

            for sym in &ext.symbols {
                if !matches!(sym.kind, SymbolKind::Struct | SymbolKind::Enum) {
                    continue;
                }
                for key in &keys {
                    types_map
                        .entry((key.clone(), sym.name.clone()))
                        .or_default()
                        .push((ext.file_path.clone(), sym.kind));
                }
            }

            if let Some(facts) = ext.rust_scope_facts.as_ref() {
                for entry in &facts.derived_traits {
                    if !entry.traits.is_empty() {
                        derives_map
                            .entry((ext.file_path.clone(), entry.type_name.clone()))
                            .or_default()
                            .extend(entry.traits.iter().cloned());
                    }
                }
            }

            let mut file_globs: Vec<String> = ext
                .imports
                .iter()
                .filter(|imp| imp.alias.as_deref() == Some("."))
                .filter_map(|imp| {
                    let root = imp
                        .module_specifier
                        .trim_start_matches("::")
                        .split("::")
                        .next()
                        .unwrap_or("");
                    (!root.is_empty()).then(|| root.to_string())
                })
                .collect();
            if !file_globs.is_empty() {
                file_globs.sort();
                file_globs.dedup();
                glob_roots_map.insert(ext.file_path.clone(), file_globs);
            }

            crate_keys_map.insert(ext.file_path.clone(), keys);
        }

        for entries in types_map.values_mut() {
            entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.as_str().cmp(b.1.as_str())));
            entries.dedup();
        }

        table.crate_keys_of_file.replace(crate_keys_map);
        table.types_in_crate.replace(types_map);
        table.derived_traits.replace(derives_map);
        table.glob_roots.replace(glob_roots_map);
        table
    }

    /// Root module segments of Rust glob `use` imports in `caller_file`.
    pub(super) fn glob_roots_of_file(&self, caller_file: &str) -> Option<&[String]> {
        self.glob_roots.get(caller_file).map(Vec::as_slice)
    }

    /// Unique declaring file of Rust `struct` `type_name` inside `caller_file`'s
    /// owning crate(s), or `None` when absent or ambiguous within that crate.
    pub(super) fn unique_struct_in_crate(
        &self,
        caller_file: &str,
        type_name: &str,
    ) -> Option<String> {
        self.unique_kind_in_crate(caller_file, type_name, |kind| kind == SymbolKind::Struct)
    }

    /// Unique declaring file of Rust `struct` or `enum` `type_name` inside
    /// `caller_file`'s owning crate(s), or `None` when absent or ambiguous.
    pub(super) fn unique_type_in_crate(
        &self,
        caller_file: &str,
        type_name: &str,
    ) -> Option<String> {
        self.unique_kind_in_crate(caller_file, type_name, |kind| {
            matches!(kind, SymbolKind::Struct | SymbolKind::Enum)
        })
    }

    fn unique_kind_in_crate(
        &self,
        caller_file: &str,
        type_name: &str,
        pred: impl Fn(SymbolKind) -> bool,
    ) -> Option<String> {
        let keys = self.crate_keys_of_file.get(caller_file)?;
        let mut files: BTreeSet<&str> = BTreeSet::new();
        for key in keys {
            if let Some(entries) = self
                .types_in_crate
                .get(&(key.clone(), type_name.to_string()))
            {
                for (decl_file, kind) in entries {
                    if pred(*kind) {
                        files.insert(decl_file.as_str());
                    }
                }
            }
        }
        (files.len() == 1).then(|| files.into_iter().next().unwrap().to_string())
    }

    /// Whether `caller_file`'s owning crate(s) declare any Rust `struct` or
    /// `enum` named `type_name`.
    pub(super) fn declares_type_in_crate(&self, caller_file: &str, type_name: &str) -> bool {
        let Some(keys) = self.crate_keys_of_file.get(caller_file) else {
            return false;
        };
        keys.iter().any(|key| {
            self.types_in_crate
                .get(&(key.clone(), type_name.to_string()))
                .is_some_and(|entries| !entries.is_empty())
        })
    }

    /// Whether `file_a` and `file_b` share an owning crate and `type_name`
    /// resolves to the same unique Rust `struct`/`enum` in that crate.
    pub(super) fn names_same_type_in_crate(
        &self,
        file_a: &str,
        file_b: &str,
        type_name: &str,
    ) -> bool {
        let (Some(keys_a), Some(keys_b)) = (
            self.crate_keys_of_file.get(file_a),
            self.crate_keys_of_file.get(file_b),
        ) else {
            return false;
        };
        if !keys_a.iter().any(|k| keys_b.contains(k)) {
            return false;
        }
        let target_a = self.unique_type_in_crate(file_a, type_name);
        target_a.is_some() && target_a == self.unique_type_in_crate(file_b, type_name)
    }

    /// Whether `(declaring_file, type_name)` carries `#[derive(trait_name)]`.
    pub(super) fn has_derived_trait(
        &self,
        declaring_file: &str,
        type_name: &str,
        trait_name: &str,
    ) -> bool {
        self.derived_traits
            .get(&(declaring_file.to_string(), type_name.to_string()))
            .is_some_and(|traits| traits.contains(trait_name))
    }

    /// Standard derivable trait supplying `method`, together with the
    /// [`UnresolvedClass`] its call should take when derived rather than
    /// hand-written.
    pub(super) fn derived_trait_for_method(
        method: &str,
    ) -> Option<(&'static str, UnresolvedClass)> {
        match method {
            "clone" | "clone_from" => Some(("Clone", UnresolvedClass::Builtin)),
            "fmt" => Some(("Debug", UnresolvedClass::Builtin)),
            "default" => Some(("Default", UnresolvedClass::Builtin)),
            "eq" | "ne" => Some(("PartialEq", UnresolvedClass::Builtin)),
            "partial_cmp" | "lt" | "le" | "gt" | "ge" => {
                Some(("PartialOrd", UnresolvedClass::Builtin))
            }
            "cmp" | "max" | "min" | "clamp" => Some(("Ord", UnresolvedClass::Builtin)),
            "hash" | "hash_slice" => Some(("Hash", UnresolvedClass::Builtin)),
            "serialize" => Some((
                "Serialize",
                UnresolvedClass::External {
                    module: "serde".to_string(),
                },
            )),
            "deserialize" => Some((
                "Deserialize",
                UnresolvedClass::External {
                    module: "serde".to_string(),
                },
            )),
            _ => None,
        }
    }
}
