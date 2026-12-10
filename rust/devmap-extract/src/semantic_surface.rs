//! Normalized cross-file semantic surface of a single [`Extraction`].
//!
//! Incremental builds compare the prior generation's [`SemanticSurface`]
//! against the current extraction's [`SemanticSurface`] to decide whether a
//! file's edit can affect other files' resolution. Every byte offset, line
//! number, docstring, and function-body-local fact is stripped so edits inside
//! function implementations compare equal and avoid invalidating callers or
//! importers.

use std::collections::{BTreeMap, BTreeSet};

use crate::gofacts::{GoRecv, GoType, GoTypeDecl, GoVar};
use crate::model::{
    Extraction, GoInterfaceMethod, GoMethodParams, JsObjectPart, JvmDeclKind, JvmModifiers,
    ReferenceKind, RustImplKind, RustScopeKind,
};

/// Normalized declaration-level summary of an [`crate::model::ExtractedSymbol`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SymbolSurface {
    pub qualified_name: String,
    pub name: String,
    pub kind: &'static str,
    pub parent_symbol: Option<String>,
    pub is_exported: bool,
    pub return_type: Option<String>,
    pub signature: Option<String>,
}

/// Normalized summary of an [`crate::model::ExtractedExport`] (without `span`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExportSurface {
    pub exported_name: String,
    pub local_name: Option<String>,
    pub module_specifier: Option<String>,
}

/// Normalized summary of a heritage reference (`Extends` / `Implements`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct HeritageSurface {
    pub is_interface: bool,
    pub name: String,
    pub enclosing_symbol: Option<String>,
    pub receiver_expr: Option<String>,
}

/// Normalized summary of a [`crate::model::JsObjectFact`] (without `start_byte`,
/// preserving source order because later writes win).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsObjectSurface {
    pub name: String,
    pub declaration: bool,
    pub in_callable: bool,
    pub conditional: bool,
    pub alias_of: Option<String>,
    pub parts: Vec<JsObjectPart>,
}

/// Normalized summary of a [`crate::gofacts::GoFunc`] (without `start`/`end` offsets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoFuncSurface {
    pub qualified_name: String,
    pub name: String,
    pub recv: Option<GoRecv>,
    pub type_params: Vec<String>,
    pub params: Vec<GoType>,
    pub results: Vec<GoType>,
}

/// Cross-file subset of [`crate::gofacts::GoFacts`] (excludes body-local
/// `locals`, `local_types`, and `call_sites`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoFactsSurface {
    pub types: Vec<GoTypeDecl>,
    pub funcs: Vec<GoFuncSurface>,
    pub vars: Vec<GoVar>,
    pub truncated: bool,
}

/// Normalized summary of a [`crate::model::JvmDeclFact`] (without byte offsets).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct JvmDeclSurface {
    pub qualified_name: String,
    pub kind: JvmDeclKind,
    pub modifiers: JvmModifiers,
    pub type_params: Vec<String>,
    pub alias_target: Option<String>,
    pub companion_name: Option<String>,
}

/// Normalized summary of a [`crate::model::RustMethodImpl`] (without `span`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RustMethodImplSurface {
    pub owner: String,
    pub method_name: String,
    pub kind: RustImplKind,
    pub module: String,
    pub specialized: bool,
}

/// Cross-file subset of [`crate::model::RustScopeFacts`] (strips byte offsets
/// and body-local block scopes / absorbed super sites).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustScopeSurface {
    pub inline_modules: BTreeSet<String>,
    pub item_macros: Vec<String>,
    pub restricted_visibility: BTreeSet<(Option<String>, String)>,
    pub cfg_symbols: BTreeSet<String>,
    pub cfg_attr_symbols: BTreeSet<String>,
    pub macros_defined: Vec<String>,
    pub macro_use: bool,
    pub macro_use_mods: Vec<String>,
    pub extern_crates: BTreeSet<(String, Option<String>, bool)>,
    pub method_impls: BTreeSet<RustMethodImplSurface>,
}

/// Complete normalized cross-file semantic surface of one extracted file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticSurface {
    pub symbols: BTreeSet<SymbolSurface>,
    pub exports: BTreeSet<ExportSurface>,
    pub heritage: BTreeSet<HeritageSurface>,
    pub go_package: Option<String>,
    pub jvm_package: Option<String>,
    pub package_scopes: BTreeSet<String>,
    pub symbol_package_scopes: BTreeSet<(String, String)>,
    pub cpp_namespace_scopes: BTreeSet<String>,
    pub csharp_namespace_scopes: BTreeSet<String>,
    pub js_objects: Vec<JsObjectSurface>,
    pub go_facts: Option<GoFactsSurface>,
    pub go_interface_methods: Vec<GoInterfaceMethod>,
    pub go_method_params: Vec<GoMethodParams>,
    pub go_member_names: Option<Vec<String>>,
    pub go_build_constrained: bool,
    pub jvm_decls: BTreeSet<JvmDeclSurface>,
    pub rust_inline_modules: Vec<String>,
    pub rust_scope_facts: Option<RustScopeSurface>,
    pub rust_deref_targets: Vec<(String, String)>,
    pub rust_blanket_impl_params: Vec<String>,
    pub swift_type_aliases: Vec<String>,
    pub tu_private_statics: Vec<String>,
}

impl SemanticSurface {
    /// Build a normalized [`SemanticSurface`] from an [`Extraction`].
    pub fn from_extraction(ext: &Extraction) -> Self {
        let symbols: BTreeSet<SymbolSurface> = ext
            .symbols
            .iter()
            .map(|sym| SymbolSurface {
                qualified_name: sym.qualified_name.clone(),
                name: sym.name.clone(),
                kind: sym.kind.as_str(),
                parent_symbol: sym.parent_symbol.clone(),
                is_exported: sym.is_exported,
                return_type: sym.return_type.clone(),
                signature: sym.signature.clone(),
            })
            .collect();

        let exports: BTreeSet<ExportSurface> = ext
            .exports
            .iter()
            .map(|exp| ExportSurface {
                exported_name: exp.exported_name.clone(),
                local_name: exp.local_name.clone(),
                module_specifier: exp.module_specifier.clone(),
            })
            .collect();

        let heritage: BTreeSet<HeritageSurface> = ext
            .references
            .iter()
            .filter(|r| {
                matches!(
                    r.kind,
                    ReferenceKind::Heritage | ReferenceKind::HeritageInterface
                )
            })
            .map(|r| HeritageSurface {
                is_interface: r.kind == ReferenceKind::HeritageInterface,
                name: r.name.clone(),
                enclosing_symbol: r.enclosing_symbol.clone(),
                receiver_expr: r.receiver_expr.clone(),
            })
            .collect();

        let package_scopes: BTreeSet<String> =
            ext.package_scopes.iter().map(|s| s.name.clone()).collect();
        let mut symbol_package_scopes: BTreeSet<(String, String)> = BTreeSet::new();
        if !ext.package_scopes.is_empty() {
            for sym in &ext.symbols {
                // Choose the innermost PackageScope containing the symbol.
                if let Some(scope) = ext
                    .package_scopes
                    .iter()
                    .filter(|s| {
                        s.span.start_byte <= sym.span.start_byte
                            && sym.span.end_byte <= s.span.end_byte
                    })
                    .min_by_key(|s| s.span.end_byte.saturating_sub(s.span.start_byte))
                {
                    symbol_package_scopes.insert((sym.qualified_name.clone(), scope.name.clone()));
                }
            }
        }

        let cpp_namespace_scopes: BTreeSet<String> = ext
            .cpp_namespace_scopes
            .iter()
            .map(|s| s.path.join("::"))
            .collect();
        let csharp_namespace_scopes: BTreeSet<String> = ext
            .csharp_namespace_scopes
            .iter()
            .map(|s| s.path.clone())
            .collect();

        let js_objects: Vec<JsObjectSurface> = ext
            .js_objects
            .iter()
            .map(|obj| JsObjectSurface {
                name: obj.name.clone(),
                declaration: obj.declaration,
                in_callable: obj.in_callable,
                conditional: obj.conditional,
                alias_of: obj.alias_of.clone(),
                parts: obj.parts.clone(),
            })
            .collect();

        let go_facts = ext.go_facts.as_ref().map(|gf| GoFactsSurface {
            types: gf.types.clone(),
            funcs: gf
                .funcs
                .iter()
                .map(|f| GoFuncSurface {
                    qualified_name: f.qualified_name.clone(),
                    name: f.name.clone(),
                    recv: f.recv.clone(),
                    type_params: f.type_params.clone(),
                    params: f.params.clone(),
                    results: f.results.clone(),
                })
                .collect(),
            vars: gf.vars.clone(),
            truncated: gf.truncated,
        });

        let jvm_decls: BTreeSet<JvmDeclSurface> = ext
            .jvm_decls
            .iter()
            .map(|d| JvmDeclSurface {
                qualified_name: d.qualified_name.clone(),
                kind: d.kind,
                modifiers: d.modifiers,
                type_params: d.type_params.clone(),
                alias_target: d.alias_target.clone(),
                companion_name: d.companion_name.clone(),
            })
            .collect();

        let rust_scope_facts = ext.rust_scope_facts.as_ref().map(|rsf| {
            let symbol_by_start: BTreeMap<usize, &str> = ext
                .symbols
                .iter()
                .map(|s| (s.span.start_byte, s.qualified_name.as_str()))
                .collect();

            let inline_modules: BTreeSet<String> = rsf
                .scopes
                .iter()
                .filter(|s| s.kind == RustScopeKind::Module && !s.name.is_empty())
                .map(|s| s.name.clone())
                .collect();

            let restricted_visibility: BTreeSet<(Option<String>, String)> = rsf
                .restricted_visibility
                .iter()
                .map(|(start, vis)| {
                    (
                        symbol_by_start.get(start).map(|q| (*q).to_string()),
                        vis.clone(),
                    )
                })
                .collect();

            let mut cfg_symbols = BTreeSet::new();
            let mut cfg_attr_symbols = BTreeSet::new();
            if !rsf.cfg_spans.is_empty() || !rsf.cfg_attr_spans.is_empty() {
                for sym in &ext.symbols {
                    let sb = sym.span.start_byte;
                    let eb = sym.span.end_byte;
                    if rsf.cfg_spans.iter().any(|&(s, e)| s <= sb && eb <= e) {
                        cfg_symbols.insert(sym.qualified_name.clone());
                    }
                    if rsf.cfg_attr_spans.iter().any(|&(s, e)| s <= sb && eb <= e) {
                        cfg_attr_symbols.insert(sym.qualified_name.clone());
                    }
                }
            }

            let (macros_defined, macro_use, macro_use_mods, extern_crates) =
                match rsf.macros.as_ref() {
                    Some(m) => (
                        m.defined.clone(),
                        m.macro_use,
                        m.macro_use_mods.clone(),
                        m.extern_crates
                            .iter()
                            .map(|ec| (ec.name.clone(), ec.alias.clone(), ec.macro_use))
                            .collect(),
                    ),
                    None => (Vec::new(), false, Vec::new(), BTreeSet::new()),
                };

            let method_impls: BTreeSet<RustMethodImplSurface> = rsf
                .method_impls
                .iter()
                .map(|mi| RustMethodImplSurface {
                    owner: mi.owner.clone(),
                    method_name: mi.method_name.clone(),
                    kind: mi.kind.clone(),
                    module: mi.module.clone(),
                    specialized: mi.specialized,
                })
                .collect();

            RustScopeSurface {
                inline_modules,
                item_macros: rsf.item_macros.clone(),
                restricted_visibility,
                cfg_symbols,
                cfg_attr_symbols,
                macros_defined,
                macro_use,
                macro_use_mods,
                extern_crates,
                method_impls,
            }
        });

        Self {
            symbols,
            exports,
            heritage,
            go_package: ext.go_package.clone(),
            jvm_package: ext.jvm_package.clone(),
            package_scopes,
            symbol_package_scopes,
            cpp_namespace_scopes,
            csharp_namespace_scopes,
            js_objects,
            go_facts,
            go_interface_methods: ext.go_interface_methods.clone(),
            go_method_params: ext.go_method_params.clone(),
            go_member_names: ext.go_member_names.clone(),
            go_build_constrained: ext.go_build_constrained,
            jvm_decls,
            rust_inline_modules: ext.rust_inline_modules.clone(),
            rust_scope_facts,
            rust_deref_targets: ext.rust_deref_targets.clone(),
            rust_blanket_impl_params: ext.rust_blanket_impl_params.clone(),
            swift_type_aliases: ext.swift_type_aliases.clone(),
            tu_private_statics: ext.tu_private_statics.clone(),
        }
    }

    /// True when a global semantic facet changed whose dependents cannot be
    /// bounded locally (Rust `Deref` targets, Rust blanket `impl` type
    /// parameters, or Swift `typealias` names).
    pub fn global_facet_differs(&self, other: &Self) -> bool {
        self.rust_deref_targets != other.rust_deref_targets
            || self.rust_blanket_impl_params != other.rust_blanket_impl_params
            || self.swift_type_aliases != other.swift_type_aliases
    }

    /// True when package identity or package-level declarations changed in a
    /// way that can affect sibling files in the same directory or package
    /// namespace without an explicit import edge.
    pub fn package_scope_changed(&self, other: &Self, language: &str) -> bool {
        if self.go_package != other.go_package
            || self.jvm_package != other.jvm_package
            || self.package_scopes != other.package_scopes
            || self.symbol_package_scopes != other.symbol_package_scopes
            || self.cpp_namespace_scopes != other.cpp_namespace_scopes
            || self.csharp_namespace_scopes != other.csharp_namespace_scopes
            || self.go_facts != other.go_facts
            || self.go_interface_methods != other.go_interface_methods
            || self.go_method_params != other.go_method_params
            || self.go_member_names != other.go_member_names
            || self.go_build_constrained != other.go_build_constrained
            || self.jvm_decls != other.jvm_decls
        {
            return true;
        }
        // In package-scoped languages where sibling files share an unqualified
        // namespace without import statements, any declaration surface change
        // can affect same-package siblings.
        let is_package_scoped_lang = matches!(
            language,
            "go" | "java" | "kotlin" | "scala" | "csharp" | "swift"
        );
        is_package_scoped_lang && self != other
    }

    /// Bare symbol names and exported names whose semantic surface entries
    /// changed between `self` and `other`.
    pub fn changed_bare_names(&self, other: &Self) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for sym in self.symbols.symmetric_difference(&other.symbols) {
            names.insert(sym.name.clone());
        }
        for exp in self.exports.symmetric_difference(&other.exports) {
            names.insert(exp.exported_name.clone());
            if let Some(local) = &exp.local_name {
                names.insert(local.clone());
            }
        }
        names
    }
}

/// Whether invalidation reaching `ext` should propagate transitively to files
/// that depend on `ext` (re-export barrels, JS object shape aggregators,
/// return-type factories, or heritage subtypes).
pub fn should_propagate_transitively(ext: &Extraction) -> bool {
    if !ext.exports.is_empty() || !ext.js_objects.is_empty() {
        return true;
    }
    if ext.language == "rust"
        && ext
            .imports
            .iter()
            .any(|imp| imp.raw_import.trim_start().starts_with("pub"))
    {
        return true;
    }
    if ext.symbols.iter().any(|sym| sym.return_type.is_some()) {
        return true;
    }
    if ext.references.iter().any(|r| {
        matches!(
            r.kind,
            ReferenceKind::Heritage | ReferenceKind::HeritageInterface
        )
    }) {
        return true;
    }
    false
}

/// Parent directory normalized with `/` separators, returning `"."` for root-level
/// paths (matching `devmap-resolve`'s `package:{dir}/{pkg}` convention).
pub fn normalized_parent_dir(file_path: &str) -> String {
    let normalized = file_path.replace('\\', "/");
    match normalized.rsplit_once('/') {
        Some((dir, _)) if !dir.is_empty() => dir.to_string(),
        _ => ".".to_string(),
    }
}

/// Virtual Go package node name matching `devmap-resolve` (`package:{dir}/{pkg}`),
/// or `None` for `package main` / empty package names.
pub fn go_package_node(file_path: &str, go_package: Option<&str>) -> Option<String> {
    let pkg = go_package.filter(|p| !p.is_empty() && *p != "main")?;
    let dir = normalized_parent_dir(file_path);
    Some(format!("package:{dir}/{pkg}"))
}

#[cfg(all(test, feature = "parse"))]
mod tests {
    use super::*;
    use crate::extract_file;

    #[test]
    fn body_only_edits_keep_semantic_surface_equal() {
        let ts_v1 = extract_file(
            "src/a.ts",
            "export function calc(x: number): number {\n  return x + 1;\n}\nexport const obj = { a: calc };\n",
        );
        let ts_v2 = extract_file(
            "src/a.ts",
            "export function calc(x: number): number {\n  const extra = x * 2;\n  return extra + 100;\n}\nexport const obj = { a: calc };\n",
        );
        assert_eq!(
            SemanticSurface::from_extraction(&ts_v1),
            SemanticSurface::from_extraction(&ts_v2),
            "TypeScript body-only edit must not change SemanticSurface"
        );

        let rs_v1 = extract_file(
            "src/a.rs",
            "pub struct S;\nimpl S {\n    pub fn run(&self) -> usize { 1 }\n}\npub fn after() -> usize { 2 }\n",
        );
        let rs_v2 = extract_file(
            "src/a.rs",
            "pub struct S;\nimpl S {\n    pub fn run(&self) -> usize {\n        let tmp = 42;\n        println!(\"{tmp}\");\n        tmp\n    }\n}\npub fn after() -> usize { 2 }\n",
        );
        assert_eq!(
            SemanticSurface::from_extraction(&rs_v1),
            SemanticSurface::from_extraction(&rs_v2),
            "Rust body-only edit must not change SemanticSurface"
        );

        let go_v1 = extract_file(
            "pkg/a.go",
            "package pkg\nfunc Work(x int) int {\n\treturn x + 1\n}\nfunc Later() int { return 0 }\n",
        );
        let go_v2 = extract_file(
            "pkg/a.go",
            "package pkg\nfunc Work(x int) int {\n\ty := x * 3\n\treturn y + 10\n}\nfunc Later() int { return 0 }\n",
        );
        assert_eq!(
            SemanticSurface::from_extraction(&go_v1),
            SemanticSurface::from_extraction(&go_v2),
            "Go body-only edit must not change SemanticSurface"
        );
    }

    #[test]
    fn semantic_edits_change_surface_and_global_facets() {
        let ts_barrel_v1 = extract_file("src/index.ts", "export { run } from './a';\n");
        let ts_barrel_v2 = extract_file("src/index.ts", "export { run } from './b';\n");
        assert_ne!(
            SemanticSurface::from_extraction(&ts_barrel_v1),
            SemanticSurface::from_extraction(&ts_barrel_v2)
        );

        let ts_ret_v1 = extract_file(
            "src/f.ts",
            "export function make(): ServiceA { return new ServiceA(); }\n",
        );
        let ts_ret_v2 = extract_file(
            "src/f.ts",
            "export function make(): ServiceB { return new ServiceB(); }\n",
        );
        assert_ne!(
            SemanticSurface::from_extraction(&ts_ret_v1),
            SemanticSurface::from_extraction(&ts_ret_v2)
        );

        let rs_impl_v1 = extract_file("src/ops.rs", "impl Alpha { pub fn work(&self) {} }\n");
        let rs_impl_v2 = extract_file("src/ops.rs", "impl Beta { pub fn work(&self) {} }\n");
        let s1 = SemanticSurface::from_extraction(&rs_impl_v1);
        let s2 = SemanticSurface::from_extraction(&rs_impl_v2);
        assert_ne!(s1, s2);
        assert!(s1.changed_bare_names(&s2).contains("work"));

        let go_pkg_v1 = extract_file("pkg/a.go", "package alpha\nfunc Do() {}\n");
        let go_pkg_v2 = extract_file("pkg/a.go", "package beta\nfunc Do() {}\n");
        let gs1 = SemanticSurface::from_extraction(&go_pkg_v1);
        let gs2 = SemanticSurface::from_extraction(&go_pkg_v2);
        assert_ne!(gs1, gs2);
        assert!(gs1.package_scope_changed(&gs2, "go"));

        let rs_deref_v1 = extract_file("src/d.rs", "struct G(Inner);\n");
        let rs_deref_v2 = extract_file(
            "src/d.rs",
            "struct G(Inner);\nimpl Deref for G { type Target = Inner; fn deref(&self) -> &Self::Target { &self.0 } }\n",
        );
        assert!(SemanticSurface::from_extraction(&rs_deref_v1)
            .global_facet_differs(&SemanticSurface::from_extraction(&rs_deref_v2)));

        let rs_blanket_v1 = extract_file("src/b.rs", "trait Show { fn show(&self); }\n");
        let rs_blanket_v2 = extract_file(
            "src/b.rs",
            "trait Show { fn show(&self); }\nimpl<T> Show for T { fn show(&self) {} }\n",
        );
        assert!(SemanticSurface::from_extraction(&rs_blanket_v1)
            .global_facet_differs(&SemanticSurface::from_extraction(&rs_blanket_v2)));

        let swift_v1 = extract_file("Sources/A.swift", "struct Item {}\n");
        let swift_v2 = extract_file(
            "Sources/A.swift",
            "struct Item {}\ntypealias Entry = Item\n",
        );
        assert!(SemanticSurface::from_extraction(&swift_v1)
            .global_facet_differs(&SemanticSurface::from_extraction(&swift_v2)));
    }
}
